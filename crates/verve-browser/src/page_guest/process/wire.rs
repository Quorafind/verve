//! 只在一对父子之间使用的协议。版本不符、截断或越界均结束本连接。
use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::super::job::{Job, Reply};
use super::super::{TabEvent, tab_session::Load};
use super::{frame::Frame, invalid};
use crate::{cookies::renderer as profile, net::renderer as network};

// 版本变动只涉及同一产物的两种角色。为后续能力单独留出版本，未知操作一律拒绝。
const MAGIC: [u8; 4] = *b"VRP\x09";
pub(super) const MAX_EVENTS: usize = 4096;
const MAX_CONTROL: usize = 40 * 1024 * 1024;
const MAX_FRAME: usize = 80 * 1024 * 1024;
const PIXELS: u32 = 1 << 31;
const TILED: u32 = 1 << 30;
const KIND: u32 = PIXELS | TILED;
const INLINE: usize = 256 * 1024;
const STACK_PAYLOAD: usize = 128;

#[derive(Serialize, Deserialize)]
pub(super) struct Start {
    pub load: Load,
    pub generation: u64,
    pub viewport: (f32, f32),
    pub scale: f32,
    pub dark: bool,
    pub visible: bool,
    pub remote_fonts: bool,
    pub network: bool,
    pub lookup_proxy: bool,
    pub rules: profile::Response,
    pub diagnostics: bool,
    pub mode: super::Mode,
    pub timings: bool,
    pub trace: bool,
}

#[derive(Serialize, Deserialize)]
pub(super) enum ToPage {
    Start(Box<Start>),
    Job { serial: u64, job: Job },
    FrameConsumed,
    Capture(u64),
    Diagnostics,
    Network(network::Response),
    Profile(u64, profile::Response),
    Interrupt,
}

#[derive(Serialize, Deserialize)]
pub(super) enum ToHost {
    Ready {
        id: u64,
        generation: u64,
        pid: u32,
    },
    Trace(super::trace::Event),
    Events(#[serde(deserialize_with = "verve_dom::bounded_vec::<_, _, MAX_EVENTS>")] Vec<TabEvent>),
    Frame(Box<Frame>),
    Observed(super::Observation),
    Screenshot(#[serde(with = "serde_bytes")] Vec<u8>),
    Hidden,
    Reply(u64, Reply),
    Network(network::Request),
    Profile(u64, profile::Request),
    #[cfg(feature = "devtools")]
    Console {
        level: u8,
        message: String,
        position: Option<(String, u32, u32)>,
    },
}

pub(super) trait Message: Serialize + DeserializeOwned {
    fn flags(&self) -> u32 {
        0
    }
    fn accepts_pixels() -> bool {
        false
    }
}

impl Message for ToPage {}

impl Message for ToHost {
    fn flags(&self) -> u32 {
        match self {
            Self::Frame(_) => TILED,
            Self::Screenshot(_) => PIXELS,
            _ => 0,
        }
    }
    fn accepts_pixels() -> bool {
        true
    }
}

fn checked_size(message: &impl Message, limit: usize) -> io::Result<usize> {
    // 大粘贴、导航和图块在分配前受相同的协议限额约束。
    let size = postcard::experimental::serialized_size(message)
        .map_err(|_| invalid("invalid renderer message"))?;
    if size == 0 || size > limit {
        return Err(invalid("renderer message too large"));
    }
    Ok(size)
}

pub(super) fn encode(message: &impl Message) -> io::Result<Vec<u8>> {
    let flags = message.flags();
    let limit = if flags != 0 { MAX_FRAME } else { MAX_CONTROL };
    let size = checked_size(message, limit)?;
    let mut data = Vec::with_capacity(size + 8);
    data.resize(8, 0);
    data = postcard::to_extend(message, data)
        .map_err(|_| invalid("cannot encode renderer message"))?;
    let length = data.len() - 8;
    if length == 0 || length > limit {
        return Err(invalid("renderer message too large"));
    }
    data[..4].copy_from_slice(&MAGIC);
    let header = length as u32 | flags;
    data[4..8].copy_from_slice(&header.to_le_bytes());
    Ok(data)
}

pub(super) fn write(writer: &mut impl Write, message: &impl Message) -> io::Result<()> {
    writer.write_all(&encode(message)?)?;
    writer.flush()
}

// 小字段合并写入，大图块由 BufWriter 直接透传，无需再分配整帧大小的 Vec。
struct PixelStream<'a, W> {
    output: &'a mut W,
    remaining: usize,
    error: &'a mut Option<io::Error>,
}

impl<W: Write> postcard::ser_flavors::Flavor for PixelStream<'_, W> {
    type Output = ();

    fn try_push(&mut self, byte: u8) -> postcard::Result<()> {
        self.try_extend(&[byte])
    }

    fn try_extend(&mut self, bytes: &[u8]) -> postcard::Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or(postcard::Error::SerializeBufferFull)?;
        self.output.write_all(bytes).map_err(|error| {
            *self.error = Some(error);
            postcard::Error::SerializeBufferFull
        })
    }

    fn finalize(self) -> postcard::Result<()> {
        if self.remaining != 0 {
            return Err(postcard::Error::SerializeBufferFull);
        }
        Ok(())
    }
}

/// 调用方须持有整条报文的写锁。写出头部后若发生错误，必须关闭连接。
pub(super) fn write_pixels(writer: &mut impl Write, mut message: ToHost) -> io::Result<()> {
    if message.flags() == 0 {
        return Err(invalid("expected renderer pixels"));
    }
    // 报文所有权留在这里。量长度时没有输出端，失败直接丢弃报文。
    if let ToHost::Frame(frame) = &mut message {
        frame.measure_rows(true);
    }
    let size = checked_size(&message, MAX_FRAME)?;
    if let ToHost::Frame(frame) = &mut message {
        frame.measure_rows(false);
    }
    let mut output = io::BufWriter::with_capacity((size + 8).min(16 * 1024), writer);
    output.write_all(&MAGIC)?;
    output.write_all(&(size as u32 | message.flags()).to_le_bytes())?;
    let mut error = None;
    let stream = PixelStream {
        output: &mut output,
        remaining: size,
        error: &mut error,
    };
    let result = postcard::serialize_with_flavor(&message, stream)
        .map_err(|_| error.unwrap_or_else(|| invalid("cannot encode renderer pixels")))
        .and_then(|()| output.flush());
    // 写入失败时禁止析构函数尝试补写不完整的报文。
    let _ = output.into_parts();
    result
}

pub(super) fn read<M: Message>(reader: &mut impl Read) -> io::Result<M> {
    let mut magic = [0; 4];
    reader.read_exact(&mut magic)?;
    if magic != MAGIC {
        return Err(invalid("renderer protocol mismatch"));
    }
    let mut size = [0; 4];
    reader.read_exact(&mut size)?;
    let header = u32::from_le_bytes(size);
    let flags = header & KIND;
    let length = (header & !KIND) as usize;
    if flags == KIND
        || (flags != 0 && !M::accepts_pixels())
        || length == 0
        || length > if flags != 0 { MAX_FRAME } else { MAX_CONTROL }
    {
        return Err(invalid("invalid renderer message length"));
    }
    let message: M = if flags == TILED && length > INLINE {
        tiled::read(reader, length)?
    } else {
        // 常见的输入、作业回执和帧额度通知只需临时借用一小段栈空间。
        let mut small;
        let mut large;
        let data = if length <= STACK_PAYLOAD {
            small = [0; STACK_PAYLOAD];
            &mut small[..length]
        } else {
            large = vec![0; length];
            large.as_mut_slice()
        };
        reader.read_exact(data)?;
        let (message, rest) =
            postcard::take_from_bytes(data).map_err(|_| invalid("invalid renderer message"))?;
        if !rest.is_empty() {
            return Err(invalid("unexpected renderer trailing data"));
        }
        message
    };
    if flags != message.flags() {
        return Err(invalid("unexpected renderer payload"));
    }
    Ok(message)
}

mod tiled;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_payload_boundary_reads_exactly_one_message() {
        for length in [STACK_PAYLOAD - 1, STACK_PAYLOAD, STACK_PAYLOAD + 1] {
            // 枚举标签和字节长度各占一个字节。以实际编码长度断言边界。
            let payload = vec![0xa5; length - 2];
            let mut packet = encode(&ToHost::Screenshot(payload.clone())).unwrap();
            assert_eq!(packet.len(), 8 + length);
            for end in [8, 9, packet.len() - 1] {
                let error = read::<ToHost>(&mut &packet[..end]).err().unwrap();
                assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
            }
            packet.extend(encode(&ToHost::Hidden).unwrap());
            let mut input = packet.as_slice();
            assert!(
                matches!(read::<ToHost>(&mut input), Ok(ToHost::Screenshot(bytes)) if bytes == payload)
            );
            assert!(matches!(read::<ToHost>(&mut input), Ok(ToHost::Hidden)));
            assert!(input.is_empty());
        }
    }

    #[test]
    fn truncated_short_control_is_not_padded_with_stack_bytes() {
        let mut packet = encode(&ToPage::Capture(128)).unwrap();
        packet.pop();
        let error = read::<ToPage>(&mut packet.as_slice()).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        // 连头部也缩短时，残缺的变长整数必须由解码器拒绝。
        packet[4] -= 1;
        let error = read::<ToPage>(&mut packet.as_slice()).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn boost_round_trip_rechecks_the_document_origin_at_execution() {
        use crate::page_guest::{WebPageGuest, tests::test_config};

        let mut guest = WebPageGuest::new(test_config((320., 180.)));
        let html = "<!doctype html><aside style='display:block!important'>ad</aside>";
        let site = "https://first.test";
        let packet = encode(&ToPage::Job {
            serial: 17,
            job: Job::Boost {
                site: site.into(),
                css: "aside { display:none !important }".into(),
                script: Some("window.fromBoost = 17".into()),
            },
        })
        .unwrap();
        let dispatch = |guest: &mut WebPageGuest| {
            let ToPage::Job { serial, job } = read::<ToPage>(&mut packet.as_slice()).unwrap()
            else {
                panic!("expected a page job")
            };
            let reply = encode(&ToHost::Reply(serial, job.apply(guest))).unwrap();
            let ToHost::Reply(17, Reply::Boost(result)) =
                read::<ToHost>(&mut reply.as_slice()).unwrap()
            else {
                panic!("unexpected boost response")
            };
            result
        };
        let display = "getComputedStyle(document.querySelector('aside')).display";
        guest.document.load_html(&mut guest.runtime, site, html);
        dispatch(&mut guest).expect("matching origin");
        assert_eq!(guest.eval_string(display).as_deref(), Ok("none"));
        assert_eq!(guest.eval_string("window.fromBoost").as_deref(), Ok("17"));

        // 在文档切换后重放同一包。即使调用方曾通过授权，也要再核对执行时的站点。
        let mut guest = WebPageGuest::new(test_config((320., 180.)));
        guest
            .document
            .load_html(&mut guest.runtime, "https://other.test/", html);
        assert!(dispatch(&mut guest).is_err());
        assert_eq!(guest.eval_string(display).as_deref(), Ok("block"));
        assert_eq!(
            guest.eval_string("typeof window.fromBoost").as_deref(),
            Ok("undefined")
        );
    }

    #[test]
    fn event_batches_preserve_order_and_limit_the_declared_count() {
        let bytes = encode(&ToHost::Events(vec![
            TabEvent::Committed {
                url: "https://example.test".into(),
            },
            TabEvent::TitleChanged("title".into()),
            TabEvent::InPageUrl {
                url: "https://example.test/#2".into(),
            },
            TabEvent::FreezeChanged {
                epoch: 7,
                frozen: true,
            },
        ]))
        .unwrap();
        let ToHost::Events(events) = read::<ToHost>(&mut bytes.as_slice()).unwrap() else {
            panic!("expected events")
        };
        assert!(matches!(events.as_slice(), [
            TabEvent::Committed { url }, TabEvent::TitleChanged(title),
            TabEvent::InPageUrl { url: next }, TabEvent::FreezeChanged { epoch: 7, frozen: true }
        ] if url == "https://example.test" && title == "title" && next.ends_with("#2")));
        let mut old = bytes;
        old[3] = 7;
        assert!(read::<ToHost>(&mut old.as_slice()).is_err());
        for count in [MAX_EVENTS, MAX_EVENTS + 1] {
            let data = encode(&ToHost::Events(vec![TabEvent::LoadStarted; count])).unwrap();
            assert_eq!(
                read::<ToHost>(&mut data.as_slice()).is_ok(),
                count == MAX_EVENTS
            );
        }
    }

    #[test]
    fn streamed_pixels_match_buffered_protocol() {
        for size in [0, 127, 128, 16 * 1024, 256 * 1024] {
            let message = ToHost::Screenshot(vec![0xab; size]);
            let mut bytes = Vec::new();
            let expected = encode(&message).unwrap();
            write_pixels(&mut bytes, message).unwrap();
            assert_eq!(bytes, expected);
            assert!(matches!(read::<ToHost>(&mut bytes.as_slice()),
                Ok(ToHost::Screenshot(data)) if data.len() == size));
        }
        let mut bytes = Vec::new();
        assert!(write_pixels(&mut bytes, ToHost::Hidden).is_err());
        assert!(bytes.is_empty());
    }

    #[test]
    fn streamed_pixels_preserve_pipe_failure() {
        struct Pipe(usize);
        impl Write for Pipe {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if self.0 == 0 {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                let count = self.0.min(data.len());
                self.0 -= count;
                Ok(count)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        for limit in [0, 2, 8, 8192] {
            let message = ToHost::Screenshot(vec![0; 256 * 1024]);
            let error = write_pixels(&mut Pipe(limit), message).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        }
    }

    #[test]
    fn version_length_truncation_and_trailing_data_are_strict() {
        let data = encode(&ToPage::FrameConsumed).unwrap();
        assert!(matches!(
            read::<ToPage>(&mut &*data),
            Ok(ToPage::FrameConsumed)
        ));
        for len in 0..data.len() {
            assert!(read::<ToPage>(&mut &data[..len]).is_err());
        }
        let mut wrong = data.clone();
        wrong[3] += 1;
        assert!(read::<ToPage>(&mut &*wrong).is_err());
        for length in [0, MAX_CONTROL as u32 + 1, PIXELS | 1] {
            let mut header = data.clone();
            header[4..8].copy_from_slice(&length.to_le_bytes());
            assert_eq!(
                read::<ToPage>(&mut &*header).err().unwrap().kind(),
                io::ErrorKind::InvalidData
            );
        }
        let mut extra = data;
        extra.push(0);
        extra[4] += 1;
        assert!(read::<ToPage>(&mut &*extra).is_err());
    }
}
