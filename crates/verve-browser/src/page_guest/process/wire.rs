//! 只在一对父子之间使用的协议。版本不符、截断或越界均结束本连接。
use std::borrow::Cow;
use std::io::{self, BufRead, Read, Write};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::super::job::{Job, Reply};
use super::super::{TabEvent, tab_session::Load};
use super::{frame::FramePacket, invalid};
use crate::{cookies::renderer as profile, net::renderer as network};

// 版本变动只涉及同一产物的两种角色。为后续能力单独留出版本，未知操作一律拒绝。
const MAGIC: [u8; 4] = *b"VRP\x0e";
pub(super) const MAX_EVENTS: usize = 4096;
const MAX_CONTROL: usize = 40 * 1024 * 1024;
const MAX_FRAME: usize = 80 * 1024 * 1024;
const PIXELS: u32 = 1 << 31;
const TILED: u32 = 1 << 30;
const KIND: u32 = PIXELS | TILED;
const INLINE: usize = 256 * 1024;
const STACK_PAYLOAD: usize = 128;
// Observed 最长 55 字节（含报头）。只把字段长度有上界的小报文放在栈上。
pub(super) const SHORT_OUTPUT: usize = 64;
// 热缓存分块上限 64 KiB。块和 End 各有一个 8 字节报头、两个标签、
// 最长 10 字节的请求号。分块另有最多 3 字节的长度。
const CACHE_CHUNK: usize = 64 * 1024;
const END_PACKET: usize = 8 + 2 + 10;
pub(super) const CACHE_BATCH: usize = CACHE_CHUNK + 2 * END_PACKET + 3;

/// Length-bounded byte vector for extension IPC frames (`<= MAX_EXTENSION_IPC_BYTES`), rejecting
/// oversized postcard length prefixes before allocating.
#[derive(Clone, Debug, Default)]
pub(super) struct BoundedExtBytes(pub Vec<u8>);

impl Serialize for BoundedExtBytes {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.0.len() > verve_extensions::MAX_EXTENSION_IPC_BYTES {
            return Err(serde::ser::Error::custom(
                "extension IPC payload exceeds limit",
            ));
        }
        serializer.serialize_bytes(&self.0)
    }
}

impl<'de> Deserialize<'de> for BoundedExtBytes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = BoundedExtBytes;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("bounded extension IPC bytes")
            }

            fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
                if v.len() > verve_extensions::MAX_EXTENSION_IPC_BYTES {
                    return Err(E::invalid_length(v.len(), &self));
                }
                Ok(BoundedExtBytes(v.to_vec()))
            }

            fn visit_byte_buf<E: serde::de::Error>(self, v: Vec<u8>) -> Result<Self::Value, E> {
                if v.len() > verve_extensions::MAX_EXTENSION_IPC_BYTES {
                    return Err(E::invalid_length(v.len(), &self));
                }
                Ok(BoundedExtBytes(v))
            }
        }
        deserializer.deserialize_byte_buf(Visitor)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum HostToFrame {
    /// Deliver a host-verified, host-origin-stamped cross-process `postMessage`.
    DeliverMessage {
        source: verve_dom::RemoteFrameSource,
        source_origin: String,
        target_origin: Option<String>,
        #[serde(with = "serde_bytes")]
        payload: Vec<u8>,
    },
    /// Notify parent renderer that its remote child `<iframe>` finished loading (fires `load`).
    MarkLoaded { owner_node: verve_dom::NodeId },
    /// Notify child renderer that an ancestor/remote frame has closed.
    MarkClosed { frame_id: verve_dom::FrameToken },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum FrameToHost {
    /// Parent renderer requests spawning or navigating an OOPIF for `owner_node`.
    NavigateChild(verve_dom::RemoteFrameRequest),
    /// Parent renderer disconnected or navigated `owner_node` back to local.
    RemoveChild { owner_node: verve_dom::NodeId },
    /// Cross-process `postMessage` sent to a direct child OOPIF or remote ancestor frame.
    PostMessage {
        target: verve_dom::RemoteFrameTarget,
        target_origin: Option<String>,
        #[serde(with = "serde_bytes")]
        payload: Vec<u8>,
    },
    /// OOPIF requests top-level navigation (re-validated by host sandbox & scheme policy).
    NavigateTop { url: String, user_activated: bool },
}

#[derive(Serialize, Deserialize)]
pub(super) struct Start {
    pub load: Load,
    pub generation: u64,
    pub viewport: (f32, f32),
    pub scale: f32,
    pub zoom: f32,
    pub dark: bool,
    pub visible: bool,
    pub remote_fonts: bool,
    /// 网页语言，见 [`verve::set_default_languages`]。
    pub languages: String,
    pub network: bool,
    pub lookup_proxy: bool,
    pub rules: profile::Response,
    pub diagnostics: bool,
    pub mode: super::Mode,
    pub timings: bool,
    pub trace: bool,
    /// Pre-matched content scripts / extension-page init delivered before HTML parsing begins.
    pub initial_extensions: BoundedExtBytes,
    /// Optional OS shared memory region for zero-copy frame pixel transport (opened before sandbox).
    pub frame_shm: Option<verve_page::shm::ShmDescriptor>,
    /// 仅实际能消费共享纹理的窗口才允许子进程向宿主发布表面。
    pub direct_surfaces: bool,
    /// Present when this renderer process hosts an out-of-process cross-origin `<iframe>` (OOPIF).
    pub remote_frame: Option<verve_dom::RemoteFrameContext>,
}

#[derive(Serialize, Deserialize)]
pub(super) enum ToPage {
    Start(Box<Start>),
    Job {
        serial: u64,
        job: Job,
    },
    FrameConsumed,
    Capture(u64),
    Diagnostics,
    Network(network::Response),
    Profile(u64, profile::Response),
    Dialog(u64, verve_dom::DialogAnswer),
    Interrupt,
    /// Extension IPC reply (`ticket != 0`) or host-pushed notification (`ticket == 0`).
    Extension(u64, BoundedExtBytes),
    /// Host-to-renderer cross-process GPU/video shared surface control (release/size/disable).
    LiveSurface(verve_page::surface::LiveSurfaceControl),
    /// Host-to-renderer OOPIF `FrameTree` command (postMessage / load / close).
    Frame(HostToFrame),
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
    Frame(FramePacket),
    Observed(super::Observation),
    Screenshot(#[serde(with = "serde_bytes")] Vec<u8>),
    Hidden,
    Reply(u64, Reply),
    Network(network::Request),
    Profile(u64, profile::Request),
    Dialog(u64, verve_dom::DialogRequest),
    /// 网页生成的文件内容，分块先于描述它的下载事件到达。
    File(#[serde(with = "serde_bytes")] Vec<u8>),
    #[cfg(feature = "devtools")]
    Console {
        level: u8,
        message: String,
        position: Option<(String, u32, u32)>,
    },
    /// Extension IPC request (`ticket != 0`) or async event (`ticket == 0`) from renderer.
    Extension(u64, BoundedExtBytes),
    /// Out-of-band cross-process GPU/video shared surface presentation or removal.
    LiveSurface(verve_page::surface::LiveSurfaceEvent),
    /// Renderer-to-host OOPIF `FrameTree` event (navigate/remove child, postMessage, top nav).
    FrameEvent(FrameToHost),
}

pub(super) trait Message: Serialize + DeserializeOwned {
    fn flags(&self) -> u32 {
        0
    }
    fn accepts_pixels() -> bool {
        false
    }
    fn read_bytes(
        reader: &mut impl BufRead,
        length: usize,
        prefix: &[u8],
    ) -> io::Result<Option<Self>>;
}

impl Message for ToPage {
    fn read_bytes(
        reader: &mut impl BufRead,
        length: usize,
        prefix: &[u8],
    ) -> io::Result<Option<Self>> {
        Ok(read_body::<u64>(reader, length, prefix, NETWORK_CHUNK)?
            .map(|(id, bytes)| Self::Network(network::Response::Chunk(id, bytes))))
    }
}

impl Message for ToHost {
    fn flags(&self) -> u32 {
        match self {
            Self::Frame(FramePacket::Update(_)) => TILED,
            Self::Screenshot(_) => PIXELS,
            _ => 0,
        }
    }
    fn accepts_pixels() -> bool {
        true
    }
    fn read_bytes(
        reader: &mut impl BufRead,
        length: usize,
        prefix: &[u8],
    ) -> io::Result<Option<Self>> {
        Ok(read_body::<()>(reader, length, prefix, SCREENSHOT)?
            .map(|((), bytes)| Self::Screenshot(bytes)))
    }
}

// postcard 枚举标签。测试用真正的序列化器核对，改动枚举顺序时须同步。
const NETWORK_CHUNK: &[u8] = &[5, 1]; // ToPage::Network(Response::Chunk)
const SCREENSHOT: &[u8] = &[5]; // ToHost::Screenshot

// 两个枚举标签、u64 请求号和 usize 长度，两个变长整数至多各占 10 字节。
// 大包只提前读固定前缀，管道分片时也不必为同一份正文分配两次。
const BYTE_PREFIX: usize = 2 + 10 + 10;
const _: () = assert!(BYTE_PREFIX <= STACK_PAYLOAD);

fn read_owned(reader: &mut impl BufRead, length: usize, prefix: &[u8]) -> io::Result<Vec<u8>> {
    let remaining = length
        .checked_sub(prefix.len())
        .ok_or_else(|| invalid("unexpected renderer prefix length"))?;
    let mut bytes = Vec::with_capacity(length);
    bytes.extend_from_slice(prefix);
    // 仅让标准库写入余下容量。Take 将本条正文末尾视作 EOF，不能吞掉下一包。
    if reader.take(remaining as u64).read_to_end(&mut bytes)? != remaining {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
    }
    Ok(bytes)
}

fn read_body<T: DeserializeOwned>(
    reader: &mut impl BufRead,
    length: usize,
    prefix: &[u8],
    tag: &[u8],
) -> io::Result<Option<(T, Vec<u8>)>> {
    let Some(fields) = prefix.strip_prefix(tag) else {
        return Ok(None);
    };
    let ((key, count), rest) = postcard::take_from_bytes::<(T, usize)>(fields)
        .map_err(|_| invalid("invalid renderer byte prefix"))?;
    if length.checked_sub(prefix.len() - rest.len()) != Some(count) {
        return Err(invalid("unexpected renderer byte length"));
    }
    Ok(Some((key, read_owned(reader, count, rest)?)))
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
    encode_reserved(message, &[], 0)
}

pub(super) fn encode_output<'a>(
    message: &ToHost,
    scratch: &'a mut [u8; SHORT_OUTPUT],
) -> io::Result<Cow<'a, [u8]>> {
    // 每帧回执和网络拉取直接编码一次。字符串、事件和其他可变长载荷
    // 仍在分配前核对原有协议上限，不尝试先序列化一部分再回退。
    if !matches!(
        message,
        ToHost::Ready { .. }
            | ToHost::Hidden
            | ToHost::Frame(FramePacket::Repeat { .. })
            | ToHost::Observed(_)
            | ToHost::Reply(_, Reply::Done)
            | ToHost::Network(network::Request::Pull(_) | network::Request::Cancel(_))
    ) {
        return encode(message).map(Cow::Owned);
    }
    let size = postcard::to_slice(message, &mut scratch[8..])
        .map_err(|_| invalid("cannot encode short renderer message"))?
        .len();
    let data = &mut scratch[..8 + size];
    fill_header(data, 0, MAX_CONTROL)?;
    Ok(Cow::Borrowed(data))
}

pub(super) fn encode_queued(message: &ToPage) -> io::Result<Vec<u8>> {
    // 写线程可直接接上已入队的 End，避免扩容时搬动整个正文。
    let tail = match message {
        ToPage::Network(network::Response::Chunk(_, bytes)) if bytes.len() <= CACHE_CHUNK => {
            END_PACKET
        }
        _ => 0,
    };
    encode_reserved(message, &[], tail)
}

// 只拼接已经排队的完整额度包。输入长度和上限校验不包含前缀。
pub(super) fn encode_input(
    serial: u64,
    input: verve_page::PageInput,
    credit: &[u8],
) -> io::Result<Vec<u8>> {
    encode_reserved(
        &ToPage::Job {
            serial,
            job: Job::Input(input),
        },
        credit,
        0,
    )
}

fn encode_reserved(message: &impl Message, prefix: &[u8], tail: usize) -> io::Result<Vec<u8>> {
    let flags = message.flags();
    let limit = if flags != 0 { MAX_FRAME } else { MAX_CONTROL };
    let size = checked_size(message, limit)?;
    let mut data = Vec::with_capacity(prefix.len() + size + 8 + tail);
    data.extend_from_slice(prefix);
    data.resize(prefix.len() + 8, 0);
    data = postcard::to_extend(message, data)
        .map_err(|_| invalid("cannot encode renderer message"))?;
    fill_header(&mut data[prefix.len()..], flags, limit)?;
    Ok(data)
}

fn fill_header(data: &mut [u8], flags: u32, limit: usize) -> io::Result<()> {
    let length = data.len() - 8;
    if length == 0 || length > limit {
        return Err(invalid("renderer message too large"));
    }
    data[..4].copy_from_slice(&MAGIC);
    let header = length as u32 | flags;
    data[4..8].copy_from_slice(&header.to_le_bytes());
    Ok(())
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
    if let ToHost::Frame(FramePacket::Update(frame)) = &mut message {
        frame.measure_rows(true);
    }
    let size = checked_size(&message, MAX_FRAME)?;
    if let ToHost::Frame(FramePacket::Update(frame)) = &mut message {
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

pub(super) fn read<M: Message>(reader: &mut impl BufRead) -> io::Result<M> {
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
    let message: M = read_payload(reader, length, flags)?;
    if flags != message.flags() {
        return Err(invalid("unexpected renderer payload"));
    }
    Ok(message)
}

fn decode<M: Message>(data: &[u8]) -> io::Result<M> {
    let (message, rest) =
        postcard::take_from_bytes(data).map_err(|_| invalid("invalid renderer message"))?;
    if !rest.is_empty() {
        return Err(invalid("unexpected renderer trailing data"));
    }
    Ok(message)
}

fn read_payload<M: Message>(reader: &mut impl BufRead, length: usize, flags: u32) -> io::Result<M> {
    // 请求和响应头通常已随报头读入。直接借用完整控制包，避免临时 Vec。
    // 不等待分片凑齐，网络正文仍走专用长度校验和所有权转移路径。
    if flags == 0 && length > STACK_PAYLOAD {
        loop {
            let buffered = match reader.fill_buf() {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Ok([]) => return Err(io::ErrorKind::UnexpectedEof.into()),
                result => result?,
            };
            if let Some(data) = buffered.get(..length)
                && (M::accepts_pixels() || !data.starts_with(NETWORK_CHUNK))
            {
                let result = decode(data);
                reader.consume(length);
                return result;
            }
            break;
        }
    }
    let mut prefix = [0; BYTE_PREFIX];
    let prefix = if length > STACK_PAYLOAD && (!M::accepts_pixels() || flags == PIXELS) {
        reader.read_exact(&mut prefix)?;
        prefix.as_slice()
    } else {
        &[]
    };
    if !prefix.is_empty()
        && let Some(message) = M::read_bytes(reader, length, prefix)?
    {
        Ok(message)
    } else if flags == TILED && length > INLINE {
        tiled::read(reader, length)
    } else {
        // 常见的输入、作业回执和帧额度通知只需临时借用一小段栈空间。
        let mut small;
        let large;
        let data = if length <= STACK_PAYLOAD {
            small = [0; STACK_PAYLOAD];
            reader.read_exact(&mut small[..length])?;
            &small[..length]
        } else {
            large = read_owned(reader, length, prefix)?;
            large.as_slice()
        };
        decode(data)
    }
}

mod tiled;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_outputs_match_vrp10_at_maximum_field_widths() {
        let mut scratch = [0xff; SHORT_OUTPUT];
        for message in [
            ToHost::Ready {
                id: u64::MAX,
                generation: u64::MAX,
                pid: u32::MAX,
            },
            ToHost::Observed(super::super::Observation {
                token: u64::MAX,
                applied: u64::MAX,
                wants_frame: true,
                revision: u64::MAX,
                items: usize::MAX,
                text: true,
                heading: 1.,
            }),
            ToHost::Hidden,
            ToHost::Reply(u64::MAX, Reply::Done),
            ToHost::Network(network::Request::Pull(u64::MAX)),
            ToHost::Network(network::Request::Cancel(u64::MAX)),
        ] {
            let bytes = encode_output(&message, &mut scratch).unwrap();
            assert!(matches!(bytes, Cow::Borrowed(_)));
            assert_eq!(bytes.as_ref(), encode(&message).unwrap());
        }
        let message = ToHost::Reply(1, Reply::Value(Ok("x".repeat(4096))));
        let bytes = encode_output(&message, &mut scratch).unwrap();
        assert!(matches!(bytes, Cow::Owned(_)));
        assert_eq!(bytes.as_ref(), encode(&message).unwrap());
    }

    #[test]
    fn cached_response_and_screenshot_read_directly_into_owned_bytes() {
        let data = vec![0xb5; 64 * 1024];
        let packet = encode(&ToPage::Network(network::Response::Chunk(
            u64::MAX,
            data.clone(),
        )))
        .unwrap();
        let length = packet.len() - 8;
        let (prefix, mut body) = packet[8..].split_at(BYTE_PREFIX);
        assert!(matches!(
            ToPage::read_bytes(&mut body, length, prefix).unwrap(),
            Some(ToPage::Network(network::Response::Chunk(u64::MAX, bytes))) if bytes == data
        ));
        assert!(body.is_empty());

        let mut shot = Vec::new();
        write_pixels(&mut shot, ToHost::Screenshot(data.clone())).unwrap();
        let length = shot.len() - 8;
        let (prefix, mut body) = shot[8..].split_at(BYTE_PREFIX);
        assert!(matches!(
            ToHost::read_bytes(&mut body, length, prefix).unwrap(),
            Some(ToHost::Screenshot(bytes)) if bytes == data
        ));
        assert!(body.is_empty());
    }

    #[test]
    fn fragmented_response_prefix_and_next_packet_stay_in_sync() {
        let data = vec![0x57; 4096];
        let mut packet = encode(&ToPage::Network(network::Response::Chunk(
            128,
            data.clone(),
        )))
        .unwrap();
        packet.extend(encode(&ToPage::FrameConsumed).unwrap());
        // 8 字节外层头之后分别留下不完整的标签、请求号、长度，或完整前缀。
        for capacity in [1, 8, 9, 11, 13, 14, packet.len()] {
            let mut input = io::BufReader::with_capacity(capacity, packet.as_slice());
            assert!(matches!(
                read::<ToPage>(&mut input).unwrap(),
                ToPage::Network(network::Response::Chunk(128, bytes)) if bytes == data
            ));
            assert!(matches!(
                read::<ToPage>(&mut input).unwrap(),
                ToPage::FrameConsumed
            ));
        }
    }

    #[test]
    fn buffered_control_borrows_body_and_consumes_exactly_one_packet() {
        struct Buffered<'a> {
            bytes: &'a [u8],
            header_left: usize,
            interrupt: bool,
        }
        impl Read for Buffered<'_> {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                assert!(out.len() <= self.header_left, "控制包正文不应再次复制");
                let n = self.bytes.read(out)?;
                self.header_left -= n;
                Ok(n)
            }
        }
        impl BufRead for Buffered<'_> {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                if std::mem::take(&mut self.interrupt) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(self.bytes)
            }
            fn consume(&mut self, n: usize) {
                self.bytes = &self.bytes[n..];
            }
        }
        let text = "a".repeat(2048);
        let mut packet = encode(&ToPage::Network(network::Response::Fail(
            42,
            "code".into(),
            text.clone(),
        )))
        .unwrap();
        let next = encode(&ToPage::FrameConsumed).unwrap();
        packet.extend_from_slice(&next);
        let mut input = Buffered {
            bytes: &packet,
            header_left: 8,
            interrupt: true,
        };
        assert!(matches!(read::<ToPage>(&mut input).unwrap(),
            ToPage::Network(network::Response::Fail(42, code, value)) if code == "code" && value == text));
        assert_eq!(input.bytes, next.as_slice());

        // 即使下一包的首字节可借用，也不能把它当成合法的正文尾部。
        let length = (packet.len() - next.len() - 8 + 1) as u32;
        packet[4..8].copy_from_slice(&length.to_le_bytes());
        assert_eq!(
            read::<ToPage>(&mut packet.as_slice()).err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn buffered_control_rejects_disguised_screenshot() {
        let mut packet = encode(&ToHost::Screenshot(vec![0x30; 256])).unwrap();
        let length = (packet.len() - 8) as u32;
        packet[4..8].copy_from_slice(&length.to_le_bytes());
        assert_eq!(
            read::<ToHost>(&mut packet.as_slice()).err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn fragmented_non_chunk_keeps_prefix_and_exact_boundary() {
        let data = "x".repeat(65_536);
        let mut packet = encode(&ToPage::Network(network::Response::Fail(
            42,
            "code".into(),
            data.clone(),
        )))
        .unwrap();
        packet.extend(encode(&ToPage::FrameConsumed).unwrap());
        let mut input = io::BufReader::with_capacity(9, packet.as_slice());
        assert!(matches!(read::<ToPage>(&mut input).unwrap(),
            ToPage::Network(network::Response::Fail(42, code, text)) if code == "code" && text == data));
        assert!(matches!(
            read::<ToPage>(&mut input).unwrap(),
            ToPage::FrameConsumed
        ));
    }

    #[test]
    fn direct_bytes_reject_truncation_and_inconsistent_lengths() {
        let mut packet =
            encode(&ToPage::Network(network::Response::Chunk(1, vec![0; 512]))).unwrap();
        let mut short = &packet[..packet.len() - 1];
        assert_eq!(
            read::<ToPage>(&mut short).err().unwrap().kind(),
            io::ErrorKind::UnexpectedEof
        );
        let length = (packet.len() - 8) as u32;
        for declared in [length - 1, length + 1] {
            packet[4..8].copy_from_slice(&declared.to_le_bytes());
            assert_eq!(
                read::<ToPage>(&mut packet.as_slice()).err().unwrap().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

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
