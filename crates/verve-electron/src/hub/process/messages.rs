//! Electron 进程消息只传结构化克隆的公开字节格式。同步回复和端口属于具体连接，
//! 由外层协议登记并分配编号，不能把本地句柄直接写到另一端。

use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};
use verve::Level;
use verve::messaging::PortEnd;

use crate::msg::{Cloned, NetError, ResourceType};

#[derive(Serialize, Deserialize)]
#[serde(remote = "Level")]
pub(crate) enum WireLevel {
    Log,
    Info,
    Warn,
    Error,
    Debug,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ResourceType")]
pub(crate) enum WireResource {
    MainFrame,
    SubFrame,
    Stylesheet,
    Script,
    Image,
    Font,
    Object,
    Xhr,
    Ping,
    CspReport,
    Media,
    WebSocket,
    Other,
}

type Headers = Vec<(String, String)>;

pub(crate) fn headers<'de, D: Deserializer<'de>>(de: D) -> Result<Headers, D::Error> {
    verve_dom::bounded_vec::<_, _, 4096>(de)
}

pub(crate) fn optional_headers<'de, D: Deserializer<'de>>(
    de: D,
) -> Result<Option<Headers>, D::Error> {
    #[derive(Deserialize)]
    struct Bounded(#[serde(deserialize_with = "headers")] Headers);

    Ok(Option::<Bounded>::deserialize(de)?.map(|value| value.0))
}

pub(crate) mod net_error {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(
        value: &Option<NetError>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        value.as_ref().map(|e| (e.code, &e.name)).serialize(s)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        de: D,
    ) -> Result<Option<NetError>, D::Error> {
        Ok(Option::<(i32, String)>::deserialize(de)?.map(|(code, name)| NetError { code, name }))
    }
}

pub(crate) mod cloned {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(value: &Cloned, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(&value.to_bytes().map_err(ser::Error::custom)?)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Cloned, D::Error> {
        let bytes = <&[u8]>::deserialize(de)?;
        Cloned::from_bytes(bytes).map_err(de::Error::custom)
    }
}

#[derive(Serialize)]
struct Borrowed<'a>(#[serde(with = "cloned")] &'a Cloned);

#[derive(Deserialize)]
struct Owned(#[serde(with = "cloned")] Cloned);

pub(crate) mod args {
    use super::*;

    const MAX_ARGS: usize = 65_536;

    pub(crate) fn serialize<S: Serializer>(values: &[Cloned], s: S) -> Result<S::Ok, S::Error> {
        if values.len() > MAX_ARGS {
            return Err(ser::Error::custom("too many IPC arguments"));
        }
        s.collect_seq(values.iter().map(Borrowed))
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<Cloned>, D::Error> {
        let args = verve_dom::bounded_vec::<_, Owned, MAX_ARGS>(de)?;
        Ok(args.into_iter().map(|arg| arg.0).collect())
    }
}

pub(crate) mod optional_cloned {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(
        value: &Option<Cloned>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        value.as_ref().map(Borrowed).serialize(s)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        de: D,
    ) -> Result<Option<Cloned>, D::Error> {
        Ok(Option::<Owned>::deserialize(de)?.map(|value| value.0))
    }
}

pub(crate) mod result {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(
        value: &Result<Cloned, Cloned>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        value.as_ref().map(Borrowed).map_err(Borrowed).serialize(s)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        de: D,
    ) -> Result<Result<Cloned, Cloned>, D::Error> {
        Ok(Result::<Owned, Owned>::deserialize(de)?
            .map(|value| value.0)
            .map_err(|value| value.0))
    }
}

pub(crate) mod exported_ports {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(ports: &[PortEnd], s: S) -> Result<S::Ok, S::Error> {
        if !ports.is_empty() {
            return Err(ser::Error::custom("message ports must be exported first"));
        }
        s.serialize_unit()
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<PortEnd>, D::Error> {
        <()>::deserialize(de)?;
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::{
        FromRenderer, PageEvent, ProtoRequest, SyncReply, ToRenderer, WebPreferences,
    };

    fn roundtrip<T: Serialize + de::DeserializeOwned>(value: T) -> T {
        let bytes = postcard::to_allocvec(&value).expect("encode");
        let (result, tail) = postcard::take_from_bytes(&bytes).expect("decode");
        assert!(tail.is_empty());
        result
    }

    #[test]
    fn ipc_preserves_argument_order_and_rejections() {
        let error = Cloned::from_error_message("TypeError", "拒绝");
        let event = FromRenderer::SendTo {
            target: 18,
            channel: "ipc".into(),
            args: vec![Cloned::undefined(), error.clone()],
        };
        let FromRenderer::SendTo {
            target: 18, args, ..
        } = roundtrip(event)
        else {
            panic!("wrong IPC event")
        };
        assert_eq!(args.len(), 2);
        assert_eq!(args[0].to_bytes(), Cloned::undefined().to_bytes());
        assert_eq!(args[1].to_bytes(), error.to_bytes());
        let reply = ToRenderer::InvokeReply {
            call: 23,
            result: Err(error.clone()),
        };
        let ToRenderer::InvokeReply {
            call: 23,
            result: Err(decoded),
        } = roundtrip(reply)
        else {
            panic!("lost rejection")
        };
        assert_eq!(decoded.to_bytes(), error.to_bytes());
    }

    #[test]
    fn local_handles_cannot_be_serialized_or_lost() {
        let (reply, rx) = SyncReply::channel();
        let sync = FromRenderer::SendSync {
            channel: "sync".into(),
            args: vec![],
            reply,
        };
        assert!(postcard::to_allocvec(&sync).is_err());
        drop(sync);
        assert!(rx.try_recv().is_err());
        let (port, _peer) = verve::messaging::remote_port_pair();
        let mut post = ToRenderer::Post {
            channel: "post".into(),
            message: Cloned::undefined(),
            ports: vec![port],
        };
        assert!(postcard::to_allocvec(&post).is_err());
        let ToRenderer::Post { ports, .. } = &mut post else {
            unreachable!()
        };
        let _exported = std::mem::take(ports);
        assert!(matches!(roundtrip(post), ToRenderer::Post { ports, .. } if ports.is_empty()));
    }

    #[test]
    fn preferences_network_and_frame_events_keep_their_values() {
        let prefs = WebPreferences {
            preload: Some("示例/preload.js".into()),
            additional_arguments: vec!["--test".into()],
            ..Default::default()
        };
        assert_eq!(roundtrip(prefs.clone()), prefs);
        let event = FromRenderer::Protocol {
            call: 9,
            session: 2,
            request: ProtoRequest {
                url: "app://test/page".into(),
                method: "POST".into(),
                headers: vec![("x-test".into(), "v".into())],
                referrer: String::new(),
                body: Some(vec![0, 255, 128]),
                resource_type: ResourceType::SubFrame,
            },
        };
        let FromRenderer::Protocol {
            call: 9,
            session: 2,
            request,
        } = roundtrip(event)
        else {
            panic!("wrong network event")
        };
        assert_eq!(request.body, Some(vec![0, 255, 128]));
        assert_eq!(request.resource_type, ResourceType::SubFrame);
        let frame = PageEvent::Frame(verve_dom::FrameEvent::Loaded { frame: 4 });
        assert_eq!(roundtrip(frame.clone()), frame);
    }

    #[test]
    fn rejects_invalid_clones_and_oversized_argument_lists() {
        #[derive(Deserialize)]
        struct Values(#[serde(with = "args")] Vec<Cloned>);
        let valid = postcard::from_bytes::<Values>(&[1, 1, 0]).expect("undefined");
        assert_eq!(valid.0.len(), 1);
        assert!(postcard::from_bytes::<Values>(&[1, 1, 255]).is_err());
        let mut oversized = postcard::to_allocvec(&65_537_u32).expect("count");
        oversized.extend([1_u8, 0].into_iter().cycle().take(2 * 65_537));
        assert!(postcard::from_bytes::<Values>(&oversized).is_err());
    }
}
