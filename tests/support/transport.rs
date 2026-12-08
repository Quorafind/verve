//! A transport for tests (`verve::transport`): it answers from a thread of its own, from canned
//! answers a test's function gives for each request, and keeps a log of what the realm asked of
//! it. The body goes out as the realm pulls it, a chunk for each pull, so a test sees how many
//! pulls a reader makes; nothing here opens a socket.

#![allow(dead_code)] // Not every test file uses every part.

use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use verve::transport::{Transport, TransportReply, TransportRequest};

/// How a canned body ends once its chunks have been pulled.
#[derive(Clone, Copy)]
pub enum Then {
    End,
    /// The connection fails with this Node code.
    Fail(&'static str),
    /// The last chunk comes again, for ever: a stream that has no end.
    Repeat,
}

/// What the transport says to one request.
pub enum Answer {
    /// A head, then the chunks one for each pull, then what `then` says.
    Head(Head),
    /// Nothing, ever.
    Silent,
    /// A failure with this Node code, where the head should have been.
    Fail(&'static str),
    /// An end where the head should have been: the server hung up unanswered.
    EndOnly,
    /// The reply is dropped unanswered.
    Dropped,
}

pub struct Head {
    status: u16,
    headers: Vec<(String, String)>,
    chunks: Vec<Vec<u8>>,
    then: Then,
    /// The head is followed at once, with no pull, by an end or by this failure.
    at_once: Option<Then>,
    /// The head is followed at once, with no pull, by every chunk and then by `then`.
    pushed: bool,
}

impl Answer {
    /// A head with this status, no headers and an empty body.
    pub fn status(status: u16) -> Self {
        Self::Head(Head {
            status,
            headers: Vec::new(),
            chunks: Vec::new(),
            then: Then::End,
            at_once: None,
            pushed: false,
        })
    }

    /// A `200` whose body is `text`, in one chunk.
    pub fn ok(text: &str) -> Self {
        Self::status(200).chunk(text)
    }

    /// A redirect with this status to `location`.
    pub fn redirect(status: u16, location: &str) -> Self {
        Self::status(status).header("location", location)
    }

    pub fn header(self, name: &str, value: &str) -> Self {
        self.edit(|head| head.headers.push((name.to_owned(), value.to_owned())))
    }

    /// One more chunk of the body.
    pub fn chunk(self, bytes: impl AsRef<[u8]>) -> Self {
        self.edit(|head| head.chunks.push(bytes.as_ref().to_vec()))
    }

    /// The end comes right after the head, with no pull: a response whose head completes it.
    pub fn ends_at_once(self) -> Self {
        self.edit(|head| head.at_once = Some(Then::End))
    }

    /// The head is followed at once, with no pull, by a failure with this Node code.
    pub fn fails_at_once(self, code: &'static str) -> Self {
        self.edit(|head| head.at_once = Some(Then::Fail(code)))
    }

    /// Every chunk, and then the end or the failure, come right after the head with no pull: a
    /// body read ahead and handed over before its reader asked, as a network service fills a
    /// page's data pipe.
    pub fn pushed(self) -> Self {
        self.edit(|head| head.pushed = true)
    }

    pub fn then(self, then: Then) -> Self {
        self.edit(|head| head.then = then)
    }

    fn edit(mut self, change: impl FnOnce(&mut Head)) -> Self {
        if let Self::Head(head) = &mut self {
            change(head);
        }
        self
    }
}

enum Command {
    Start(Box<TransportRequest>, TransportReply),
    Pull(u64),
    Cancel(u64),
    /// Answered once every command before it has been handled.
    Flush(Sender<()>),
}

/// The transport. Its log has a line for each thing asked of it, with the request's path:
/// `start GET /a`, `pull /a`, `cancel /a`, and `double pull /a` when a pull came while another
/// was unanswered, `cancel after the end /a` when a request it had finished was cancelled.
pub struct Fake {
    commands: Sender<Command>,
    requests: Arc<Mutex<Vec<TransportRequest>>>,
    log: Arc<Mutex<Vec<String>>>,
}

impl Fake {
    /// A transport answering each request as `answer` says.
    pub fn new(answer: impl Fn(&TransportRequest) -> Answer + Send + 'static) -> Arc<Self> {
        let (commands, inbox) = channel();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::new(Mutex::new(Vec::new()));
        let (seen, noted) = (Arc::clone(&requests), Arc::clone(&log));
        std::thread::spawn(move || serve(&inbox, &answer, &seen, &noted));
        Arc::new(Self {
            commands,
            requests,
            log,
        })
    }

    /// Every request it was given, in order.
    pub fn requests(&self) -> Vec<TransportRequest> {
        self.requests.lock().unwrap().clone()
    }

    pub fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    /// How many lines of the log are `line`.
    pub fn count(&self, line: &str) -> usize {
        self.log().iter().filter(|noted| *noted == line).count()
    }

    /// Waits until `line` is in the log: the transport's thread has its own pace.
    pub fn wait_for(&self, line: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.count(line) == 0 {
            assert!(
                Instant::now() < deadline,
                "no `{line}` in the log: {:?}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Waits until the transport's thread has handled everything sent to it so far, so a line
    /// that is not in the log yet is not one still in the channel.
    pub fn flush(&self) {
        let (done, handled) = channel();
        self.send(Command::Flush(done));
        handled
            .recv_timeout(Duration::from_secs(10))
            .expect("the transport's thread handles its commands");
    }

    fn send(&self, command: Command) {
        // The thread ends with the test; a request that comes after is not answered.
        let _ = self.commands.send(command);
    }
}

impl Transport for Fake {
    fn start(&self, request: TransportRequest, reply: TransportReply) {
        self.send(Command::Start(Box::new(request), reply));
    }

    fn pull(&self, id: u64) {
        self.send(Command::Pull(id));
    }

    fn cancel(&self, id: u64) {
        self.send(Command::Cancel(id));
    }
}

/// A request under way: its reply, and what it still owes.
struct Open {
    reply: TransportReply,
    path: String,
    chunks: VecDeque<Vec<u8>>,
    last: Vec<u8>,
    then: Then,
    /// A pull has come that no chunk has answered.
    asked: bool,
}

impl Open {
    fn next_chunk(&mut self) -> Option<Vec<u8>> {
        let chunk = self
            .chunks
            .pop_front()
            .or_else(|| matches!(self.then, Then::Repeat).then(|| self.last.clone()))?;
        self.last.clone_from(&chunk);
        Some(chunk)
    }
}

fn note(log: &Mutex<Vec<String>>, line: String) {
    log.lock().unwrap().push(line);
}

/// The transport's thread: what it has open, and what it has finished, by request id.
struct Served<'a> {
    open: HashMap<u64, Open>,
    finished: HashMap<u64, String>,
    log: &'a Mutex<Vec<String>>,
}

impl Served<'_> {
    /// Answers a new request as `answered` says.
    fn start(&mut self, id: u64, path: String, answered: Answer, reply: TransportReply) {
        match answered {
            Answer::Head(head) => {
                let reason = verve::status_text(head.status).to_owned();
                reply.head(head.status, reason, head.headers);
                if let Some(sudden) = head.at_once {
                    match sudden {
                        Then::Fail(code) => reply.fail(code, format!("{code} mid-body")),
                        _ => reply.end(),
                    }
                    self.finished.insert(id, path);
                    return;
                }
                if head.pushed {
                    for chunk in head.chunks {
                        reply.chunk(chunk);
                    }
                    match head.then {
                        Then::Fail(code) => reply.fail(code, format!("{code} mid-body")),
                        _ => reply.end(),
                    }
                    self.finished.insert(id, path);
                    return;
                }
                let chunks = head.chunks.into();
                self.keep(id, path, reply, (chunks, head.then));
            }
            Answer::Silent => self.keep(id, path, reply, (VecDeque::new(), Then::End)),
            Answer::Fail(code) => {
                reply.fail(code, format!("{code} for {path}"));
                self.finished.insert(id, path);
            }
            Answer::EndOnly => {
                reply.end();
                self.finished.insert(id, path);
            }
            Answer::Dropped => {
                drop(reply);
                self.finished.insert(id, path);
            }
        }
    }

    /// A request that waits for its pulls, with the chunks it owes and how its body ends.
    fn keep(
        &mut self,
        id: u64,
        path: String,
        reply: TransportReply,
        (chunks, then): (VecDeque<Vec<u8>>, Then),
    ) {
        let entry = Open {
            reply,
            path,
            chunks,
            last: Vec::new(),
            then,
            asked: false,
        };
        self.open.insert(id, entry);
    }

    /// One more chunk of `id`'s body, or its end.
    fn pull(&mut self, id: u64) {
        let Some(entry) = self.open.get_mut(&id) else {
            return;
        };
        note(self.log, format!("pull {}", entry.path));
        if std::mem::replace(&mut entry.asked, true) {
            note(self.log, format!("double pull {}", entry.path));
        }
        if let Some(chunk) = entry.next_chunk() {
            entry.asked = false;
            entry.reply.chunk(chunk);
            return;
        }
        let Some(entry) = self.open.remove(&id) else {
            return;
        };
        match entry.then {
            Then::Fail(code) => entry.reply.fail(code, format!("{code} mid-body")),
            _ => entry.reply.end(),
        }
        self.finished.insert(id, entry.path);
    }

    fn cancel(&mut self, id: u64) {
        match (self.open.remove(&id), self.finished.get(&id)) {
            (Some(entry), _) => note(self.log, format!("cancel {}", entry.path)),
            (None, Some(path)) => note(self.log, format!("cancel after the end {path}")),
            (None, None) => note(self.log, format!("cancel of nothing {id}")),
        }
    }
}

fn serve(
    inbox: &Receiver<Command>,
    answer: &dyn Fn(&TransportRequest) -> Answer,
    requests: &Mutex<Vec<TransportRequest>>,
    log: &Mutex<Vec<String>>,
) {
    let mut served = Served {
        open: HashMap::new(),
        finished: HashMap::new(),
        log,
    };
    for command in inbox {
        match command {
            Command::Start(request, reply) => {
                let path = request.url.path().to_owned();
                note(log, format!("start {} {path}", request.method));
                let answered = answer(&request);
                let id = request.id;
                requests.lock().unwrap().push(*request);
                served.start(id, path, answered, reply);
            }
            Command::Pull(id) => served.pull(id),
            Command::Cancel(id) => served.cancel(id),
            Command::Flush(done) => {
                let _ = done.send(());
            }
        }
    }
}
