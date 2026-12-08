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
    /// The reply is dropped unanswered.
    Dropped,
}

pub struct Head {
    status: u16,
    headers: Vec<(String, String)>,
    chunks: Vec<Vec<u8>>,
    then: Then,
}

impl Answer {
    /// A head with this status, no headers and an empty body.
    pub fn status(status: u16) -> Self {
        Self::Head(Head {
            status,
            headers: Vec::new(),
            chunks: Vec::new(),
            then: Then::End,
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

fn serve(
    inbox: &Receiver<Command>,
    answer: &dyn Fn(&TransportRequest) -> Answer,
    requests: &Mutex<Vec<TransportRequest>>,
    log: &Mutex<Vec<String>>,
) {
    let mut open: HashMap<u64, Open> = HashMap::new();
    let mut finished: HashMap<u64, String> = HashMap::new();
    for command in inbox {
        match command {
            Command::Start(request, reply) => {
                let path = request.url.path().to_owned();
                note(log, format!("start {} {path}", request.method));
                let answered = answer(&request);
                let id = request.id;
                requests.lock().unwrap().push(*request);
                match answered {
                    Answer::Head(head) => {
                        let reason = verve::status_text(head.status).to_owned();
                        reply.head(head.status, reason, head.headers);
                        let entry = Open {
                            reply,
                            path,
                            chunks: head.chunks.into(),
                            last: Vec::new(),
                            then: head.then,
                            asked: false,
                        };
                        open.insert(id, entry);
                    }
                    Answer::Silent => {
                        let (chunks, then) = (VecDeque::new(), Then::End);
                        let (last, asked) = (Vec::new(), false);
                        let entry = Open {
                            reply,
                            path,
                            chunks,
                            last,
                            then,
                            asked,
                        };
                        open.insert(id, entry);
                    }
                    Answer::Fail(code) => {
                        reply.fail(code, format!("{code} for {path}"));
                        finished.insert(id, path);
                    }
                    Answer::Dropped => {
                        drop(reply);
                        finished.insert(id, path);
                    }
                }
            }
            Command::Pull(id) => {
                let Some(entry) = open.get_mut(&id) else {
                    continue;
                };
                note(log, format!("pull {}", entry.path));
                if std::mem::replace(&mut entry.asked, true) {
                    note(log, format!("double pull {}", entry.path));
                }
                match entry.next_chunk() {
                    Some(chunk) => {
                        entry.asked = false;
                        entry.reply.chunk(chunk);
                    }
                    None => {
                        let entry = open.remove(&id).expect("an open request");
                        match entry.then {
                            Then::Fail(code) => entry.reply.fail(code, format!("{code} mid-body")),
                            _ => entry.reply.end(),
                        }
                        finished.insert(id, entry.path);
                    }
                }
            }
            Command::Cancel(id) => match (open.remove(&id), finished.get(&id)) {
                (Some(entry), _) => {
                    note(log, format!("cancel {}", entry.path));
                }
                (None, Some(path)) => note(log, format!("cancel after the end {path}")),
                (None, None) => note(log, format!("cancel of nothing {id}")),
            },
        }
    }
}
