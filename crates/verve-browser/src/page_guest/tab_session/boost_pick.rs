//! 拾取只在释放时请求一次，不随帧同步整棵 DOM。
use super::{Job, Renderer, Reply, TabSession, WebPageGuest};
use crate::boosts::{PickPath, origin, pick_element, pick_path};
use verve_dom::NodeId;

impl TabSession {
    /// 仅本地渲染可直接使用宿主快照。失去渲染器时拒绝拾取。
    pub(crate) fn request_boost_pick(
        &self,
        site: &str,
        node: NodeId,
        point: [f32; 2],
    ) -> Result<Option<async_channel::Receiver<Option<PickPath>>>, ()> {
        let renderer = self.renderer.as_ref().ok_or(())?;
        if matches!(renderer, Renderer::Local(_)) {
            return Ok(None);
        }
        let (tx, rx) = async_channel::bounded(1);
        let wake = self.wake.clone();
        renderer.request(
            Job::PickBoost {
                site: site.to_owned(),
                node,
                point,
            },
            move |reply| {
                let path = match reply {
                    Reply::PickBoost(path) => path,
                    _ => None,
                };
                if tx.try_send(path).is_ok() {
                    wake();
                }
            },
        );
        Ok(Some(rx))
    }
}

impl WebPageGuest {
    pub(in crate::page_guest) fn pick_boost(
        &mut self,
        site: &str,
        node: NodeId,
        [x, y]: [f32; 2],
    ) -> Option<PickPath> {
        if self.lifecycle.frozen || self.document.is_hidden() || !x.is_finite() || !y.is_finite() {
            return None;
        }
        self.flush_viewport();
        self.flush_pointer_move();
        if self.document.awaiting_commit() || origin(&self.document.url()).as_deref() != Some(site)
        {
            return None;
        }
        let hit = self.document.hit_test(x, y)?;
        let dom = self.document.dom();
        if pick_element(&dom, hit) != Some(node) || !dom.is_connected(node) {
            return None;
        }
        pick_path(&dom, node).map(|(path, _)| path)
    }
}
