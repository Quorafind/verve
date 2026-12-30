//! 投影与像素、命中框分别更新。复用时仍向 UI 提交快照，避免漏掉本帧输入法和菜单状态。

use std::io;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use verve_dom::{HostSnapshot, NodeId, Snapshot};

const CACHE_BYTES: usize = 256 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) enum Projection {
    Full(Arc<HostSnapshot>),
    Reuse(u64),
}

#[derive(Default)]
pub(super) struct Sender {
    previous: Option<Arc<HostSnapshot>>,
}

impl Sender {
    pub(super) fn project(
        &mut self,
        view: &Snapshot,
        visible: impl IntoIterator<Item = NodeId>,
    ) -> Projection {
        match HostSnapshot::capture_changed(view, visible, self.previous.as_deref()) {
            Some(snapshot) => self.replace(snapshot),
            None => Projection::Reuse(view.revision),
        }
    }

    fn replace(&mut self, snapshot: HostSnapshot) -> Projection {
        let snapshot = Arc::new(snapshot);
        // 超过预算的整帧也会替换接收端基线，必须同时忘记旧的比较对象。
        self.previous = snapshot.fits_cache(CACHE_BYTES).then(|| snapshot.clone());
        Projection::Full(snapshot)
    }
}

#[derive(Default)]
pub(super) struct Receiver {
    previous: Option<Snapshot>,
}

impl Receiver {
    pub(super) fn decode(&mut self, msg: Projection) -> io::Result<Snapshot> {
        let snapshot = match msg {
            Projection::Full(full) => Arc::unwrap_or_clone(full).into_snapshot()?,
            Projection::Reuse(revision) => {
                let previous = self
                    .previous
                    .as_ref()
                    .ok_or_else(|| super::invalid("missing renderer projection baseline"))?;
                HostSnapshot::revised(previous, revision)
            }
        };
        self.previous = Some(snapshot.clone());
        Ok(snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projection_reuses_only_a_matching_baseline_and_preserves_versions() {
        // 直接构造最小合法报文，避免为协议测试启动 JS 运行时。
        let make = |revision: u64, url: &str| -> HostSnapshot {
            serde_json::from_value(serde_json::json!({
                "revision": revision, "url": url, "base": null, "viewport": [320, 240],
                "dpr": 1, "roots": [0, 0, 0], "focused": null, "field": null,
                "nodes": [{"id": 0, "parent": null, "kind": "Document",
                           "no_pointer": false, "no_select": false}]
            }))
            .unwrap()
        };
        let mut sender = Sender::default();
        let mut receiver = Receiver::default();
        let first = sender.project(&make(5, "a").into_snapshot().unwrap(), []);
        let bytes = postcard::to_allocvec(&first).unwrap();
        let old = receiver
            .decode(postcard::from_bytes(&bytes).unwrap())
            .unwrap();
        let next = sender.project(&make(6, "a").into_snapshot().unwrap(), []);
        let bytes = postcard::to_allocvec(&next).unwrap();
        assert!(bytes.len() <= 2);
        let new = receiver
            .decode(postcard::from_bytes(&bytes).unwrap())
            .unwrap();
        assert_eq!((old.dom.revision, old.revision), (5, 5));
        assert_eq!((new.dom.revision, new.revision), (6, 6));
        assert!(Receiver::default().decode(next).is_err());
        let b = make(6, "b").into_snapshot().unwrap();
        assert!(matches!(sender.project(&b, []), Projection::Full(_)));
        assert!(matches!(sender.project(&b, []), Projection::Reuse(6)));
        assert!(matches!(
            sender.replace(make(6, &"x".repeat(CACHE_BYTES))),
            Projection::Full(_)
        ));
        assert!(matches!(sender.project(&b, []), Projection::Full(_)));
    }
}
