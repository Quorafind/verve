//! Transitions and animations (CSS Transitions 1, CSS Animations 1, Web Animations 1): what a
//! property's value is between the two the cascade gives it, and the events that mark the way.
//!
//! The timeline lives in the document's state and moves a frame at a time, so `getComputedStyle`
//! reads the value of the moment and the events fall on the frame they belong to. Nothing here
//! runs unless something animates: the store is empty, and a restyle looks only at the nodes it
//! restyled. What a script asks of an animation (play it, move it, change its rate) takes effect
//! at the next frame, as it does in a browser, so it does not depend on when the last one was.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

mod control;
mod declared;
mod events;
mod keyframes;
mod scroll;
mod timing;

use declared::{
    CssAnimation, animations, discrete_transition_value, dom_depth, has_font_relative_unit,
    inherits_transitioning_property, needs_starting_style, resolved_transition_value, transitions,
};
pub(crate) use events::{Event, EventKind, Outcome};
pub(crate) use keyframes::Keyframes;
use keyframes::join_position_axes;
pub use scroll::{ScrollAnimSpec, ScrollAxis, ScrollSource, ScrollTimeline};
pub(crate) use timing::{Direction, Fill, PlayState, Timing};

use super::cascade::{Computed, Style, starting_style_of};
use super::easing::Easing;
use super::interpolate::{can_interpolate_property_ex, interpolate_property_ex, is_not_animatable};
use super::post::{Surroundings, font_size_of};
use super::pseudo::{PseudoBox, PseudoElement};
use super::shorthand::expansion as shorthand_expansion;
use super::styler::Styler;
use crate::dom::{Dom, NodeId};

pub(crate) type RestartInputs<'a> = (
    &'a HashMap<NodeId, Option<Arc<Style>>>,
    &'a HashMap<(NodeId, PseudoElement), PseudoBox>,
    &'a Computed,
);

/// What an animation drives.
enum Drives {
    Transition {
        property: String,
        from: String,
        to: String,
        allow_discrete: bool,
        allow_keywords: bool,
    },
    Animation {
        name: String,
        keyframes: Arc<Keyframes>,
        /// How it moves from one keyframe to the next, when the keyframe says nothing.
        interval: Easing,
        /// Optional scroll-driven timeline (`animation-timeline: scroll(...)`).
        timeline: Option<ScrollTimeline>,
        /// Position within `animation-name` list for composite ordering.
        list_index: usize,
    },
    Script {
        raw: Arc<Keyframes>,
        keyframes: Arc<Keyframes>,
    },
}

/// One transition or animation, running or kept after it ended.
pub(crate) struct Running {
    pub(crate) id: u32,
    pub(crate) node: NodeId,
    /// `None` for the element itself, `Some(Before | After)` for a generated pseudo-element.
    pub(crate) pseudo: Option<PseudoElement>,
    drives: Drives,
    pub(crate) timing: Timing,
    /// The time on the timeline `offset` was the animation's own; `None` while it waits for the
    /// next frame to say, or while it is held.
    pub(crate) start: Option<f64>,
    /// How far into its effect it was at `start`, or where it waits to begin.
    pub(crate) offset: f64,
    /// Where a paused or finished animation stands.
    pub(crate) hold: Option<f64>,
    /// How fast it goes: `-1` for one played in reverse.
    pub(crate) rate: f64,
    pub(crate) state: PlayState,
    /// The element's own style, for the parts a keyframe leaves out.
    base: Arc<Style>,
    /// Whether it has ever been given a place on the timeline.
    begun: bool,
    /// Whether its start has been announced.
    announced: bool,
    /// The iteration last announced, for `animationiteration`.
    iteration: f64,
}

impl Running {
    /// `propertyName` for a transition, `animationName` for an animation.
    pub(crate) fn name(&self) -> &str {
        match &self.drives {
            Drives::Transition { property, .. } => property,
            Drives::Animation { name, .. } => name,
            Drives::Script { .. } => "",
        }
    }

    /// Whether a script made it, with `element.animate()`.
    pub(crate) fn is_script(&self) -> bool {
        matches!(self.drives, Drives::Script { .. })
    }

    /// Whether it is a CSS transition.
    pub(crate) fn is_transition(&self) -> bool {
        matches!(self.drives, Drives::Transition { .. })
    }

    /// Whether this animation is driven by a scroll timeline instead of wall-clock time.
    pub(crate) fn is_scroll_driven(&self) -> bool {
        matches!(
            self.drives,
            Drives::Animation {
                timeline: Some(_),
                ..
            }
        )
    }

    /// Whether this animation is waiting for its first frame anchor (`Animation.pending`).
    pub(crate) fn is_pending(&self) -> bool {
        self.state == PlayState::Running && self.start.is_none()
    }

    /// Snapshot of keyframes for `KeyframeEffect.prototype.getKeyframes()`.
    pub(crate) fn keyframes_snapshot(&self) -> Vec<keyframes::KeyframeSnapshot> {
        match &self.drives {
            Drives::Transition {
                property, from, to, ..
            } => vec![
                (None, 0., vec![(property.clone(), from.clone())], None, None),
                (None, 1., vec![(property.clone(), to.clone())], None, None),
            ],
            Drives::Animation { keyframes, .. } => keyframes.raw_frames(),
            Drives::Script { raw, .. } => raw.raw_frames(),
        }
    }

    /// Position in `animation-name` list for CSS animations, `0` otherwise.
    fn list_index(&self) -> usize {
        match self.drives {
            Drives::Animation { list_index, .. } => list_index,
            _ => 0,
        }
    }

    /// Replaces the keyframes of a script animation (`KeyframeEffect.prototype.setKeyframes`).
    pub(crate) fn set_keyframes(&mut self, keyframes: Arc<Keyframes>) {
        if let Drives::Script {
            raw,
            keyframes: slot,
        } = &mut self.drives
        {
            *raw = keyframes.clone();
            *slot = keyframes;
        }
    }

    /// Milliseconds into its effect at `now`: where it stands, a held one where it is held.
    pub(crate) fn time(&self, now: f64) -> f64 {
        match (self.hold, self.start) {
            (Some(held), _) => held,
            (None, Some(start)) => self.offset + (now - start) * self.rate,
            (None, None) => self.offset,
        }
    }

    /// The time it has been active at `time`, the delay and the end left out: what the events
    /// call `elapsedTime`.
    fn active_at(&self, time: f64) -> f64 {
        let active = self.timing.active();
        (time - self.timing.delay).clamp(0., if active.is_finite() { active } else { f64::MAX })
    }

    /// How long it had been active when it began, if its delay was negative.
    fn head_start(&self) -> f64 {
        let active = self.timing.active();
        (-self.timing.delay).clamp(0., if active.is_finite() { active } else { f64::MAX })
    }

    /// Whether it has got to the end it plays towards.
    fn is_over(&self, now: f64) -> bool {
        let time = self.time(now);
        if self.rate < 0. {
            time <= 0.
        } else {
            self.rate > 0. && self.timing.iterations.is_finite() && time >= self.timing.end()
        }
    }

    fn iteration_at(&self, now: f64) -> f64 {
        let active = self.time(now) - self.timing.delay;
        if active <= 0.
            || !active.is_finite()
            || self.timing.duration <= 0.
            || !self.timing.duration.is_finite()
        {
            return 0.;
        }
        let raw = (active / self.timing.duration).floor();
        if raw.is_finite() { raw.max(0.) } else { 0. }
    }

    /// The properties it sets at `now`.
    fn values(
        &self,
        now: f64,
        registered: &crate::fxhash::FxHashMap<String, String>,
    ) -> Option<Style> {
        if self.state == PlayState::Idle {
            return None;
        }
        let progress = self.timing.progress(self.time(now))?;
        match &self.drives {
            Drives::Transition {
                property,
                from,
                to,
                allow_discrete,
                allow_keywords,
            } => {
                let mut style = Style::new();
                let value = if property.starts_with("--") {
                    if let Some(syntax) = registered.get(property) {
                        keyframes::interpolate_registered_custom(syntax, from, to, progress)
                    } else {
                        if progress < 0.5 { from } else { to }.clone()
                    }
                } else if *allow_discrete
                    && !can_interpolate_property_ex(property, from, to, *allow_keywords)
                {
                    discrete_transition_value(property, from, to, progress)
                } else {
                    interpolate_property_ex(property, from, to, progress, *allow_keywords)
                };
                style.insert(property.clone(), value);
                Some(style)
            }
            Drives::Animation {
                keyframes,
                interval,
                ..
            } => Some(keyframes.style_at_with_registered(
                &self.base,
                progress,
                interval,
                self.timing.composite,
                registered,
            )),
            Drives::Script { keyframes, .. } => Some(keyframes.style_at_with_registered(
                &self.base,
                progress,
                &Easing::Linear,
                self.timing.composite,
                registered,
            )),
        }
    }

    /// Where it is in the order the cascade gives animations: transitions under CSS animations
    /// under a script's.
    fn layer(&self) -> u8 {
        match self.drives {
            Drives::Transition { .. } => 0,
            Drives::Animation { .. } => 1,
            Drives::Script { .. } => 2,
        }
    }

    /// An event of its own at `now`, `elapsed` ms into its active time.
    fn event(&self, kind: EventKind, elapsed: f64, now: f64) -> Event {
        Event {
            id: self.id,
            node: self.node,
            pseudo: self.pseudo,
            kind,
            name: self.name().to_owned(),
            elapsed,
            time: self.time(now),
            script: self.is_script(),
            silent: false,
        }
    }

    /// The kind of event that tells it ended.
    fn ending(&self) -> EventKind {
        match self.drives {
            Drives::Transition { .. } => EventKind::TransitionEnd,
            Drives::Animation { .. } => EventKind::AnimationEnd,
            Drives::Script { .. } => EventKind::Finish,
        }
    }

    /// The kind of event that tells it was cancelled.
    fn cancelled(&self) -> EventKind {
        match self.drives {
            Drives::Transition { .. } => EventKind::TransitionCancel,
            Drives::Animation { .. } => EventKind::AnimationCancel,
            Drives::Script { .. } => EventKind::Cancel,
        }
    }
}

/// Every transition and animation the document runs, and the events the last frame queued.
#[derive(Default)]
pub(crate) struct AnimationStore {
    running: Vec<Running>,
    events: Vec<Event>,
    disconnected_events: Vec<Event>,
    disconnected_targets: HashSet<NodeId>,
    next_id: u32,
    /// The time of the last frame.
    now: f64,
    /// How many nodes a restyle has looked at for animations, over the store's life.
    examined: usize,
    /// Active `@property` syntax definitions (`--name -> syntax`) for typed custom-property interpolation.
    registered: crate::fxhash::FxHashMap<String, String>,
}

fn has_animation_name(style: &Style) -> bool {
    style
        .get("animation-name")
        .is_some_and(|name| name.trim() != "none")
}

/// 限于没有运行中目标、关键帧及伪元素的宿主。首次样式没有旧端点；
/// 有起始样式时祖先显隐也可能触发过渡，仍需走完整判定。
fn idle_transition(style: &Style, old: Option<&Style>, has_starting_style: bool) -> bool {
    let properties = style.get("transition-property");
    if properties.is_some_and(|p| p.trim() == "none") {
        return true;
    }
    if has_starting_style {
        return false;
    }
    let Some(old) = old else { return true };
    // 显式自定义属性可能仅存储层不同，不能只比较普通属性。
    if properties.is_some_and(|p| p.contains("--") || p.contains('\\')) {
        return false;
    }
    if old.for_each_plain_diff(style, |_| false) {
        return true;
    }
    same_explicit_endpoints(style, old)
}

/// 仅处理明确列出的长属性。resolved_transition_value 对这两项不读取
/// currentColor；字体相同且共用 root_font 时，相同原值必得到相同端点。
fn same_explicit_endpoints(style: &Style, old: &Style) -> bool {
    style.get("transition-property").is_some_and(|list| {
        list.split(',')
            .map(str::trim)
            .all(|name| matches!(name, "opacity" | "transform") && old.get(name) == style.get(name))
            && old.get("font-size") == style.get("font-size")
            && old.get("display") == style.get("display")
    })
}

/// 只有新声明能启动动画。旧声明、伪元素消失时，运行中的目标仍要进入取消流程。
fn pseudo_restart_hosts(
    (before, before_pseudo, after): RestartInputs<'_>,
    nodes: &[NodeId],
    running: &[Running],
    running_nodes: &HashSet<NodeId>,
    has_starting_style: bool,
) -> HashSet<NodeId> {
    let mut hosts: HashSet<_> = running
        .iter()
        .filter(|r| r.pseudo.is_some())
        .map(|r| r.node)
        .collect();
    let pseudos = after.cascaded_pseudo_map();
    let needs_restart = |node, part, style: &Style| {
        if has_animation_name(style) {
            return true;
        }
        if style.get("transition-duration").is_none() {
            return false;
        }
        if has_starting_style || running_nodes.contains(&node) {
            return true;
        }
        let Some(old) = before_pseudo.get(&(node, part)).map(|b| &*b.style) else {
            return true;
        };
        // 宿主的声明仍由 restart_candidates 独立处理。无起始样式、无活动目标时，
        // 祖先显隐不能让相同的伪元素端点开始过渡，也没有待取消的事件。
        if old.get("transition-duration").is_none()
            || has_animation_name(old)
            || !same_explicit_endpoints(style, old)
        {
            return true;
        }
        match (before.get(&node), after.cascaded_ref(node)) {
            (Some(Some(prev)), Some(next)) => prev.get("display") != next.get("display"),
            _ => true,
        }
    };
    // 少量高度依赖节点刷新时，避免扫描整个文档的伪元素。
    if nodes.len() < pseudos.len() / 2 {
        for &node in nodes {
            if [PseudoElement::Before, PseudoElement::After]
                .into_iter()
                .any(|part| {
                    pseudos
                        .get(&(node, part))
                        .is_some_and(|b| needs_restart(node, part, &b.style))
                })
            {
                hosts.insert(node);
            }
        }
    } else {
        for (&(node, part), pseudo) in pseudos.iter() {
            if needs_restart(node, part, &pseudo.style) {
                hosts.insert(node);
            }
        }
    }
    hosts
}

/// CSS 变量变化可能让整棵树重新计算样式。先筛出实际要处理的宿主，
/// 再为它们计算深度，避免一个活动动画让所有节点都走两次祖先链。
fn restart_candidates(
    dom: &Dom,
    (before, before_pseudo, after): RestartInputs<'_>,
    nodes: &[NodeId],
    running: &HashSet<NodeId>,
    pseudos: &HashSet<NodeId>,
    has_starting_style: bool,
) -> Vec<NodeId> {
    let mut ordered = Vec::new();
    let mut seen = HashSet::new();
    let mut needs_transition_order = !running.is_empty();
    for &node in nodes {
        let Some(style) = after.cascaded_ref(node) else {
            continue;
        };
        let named = has_animation_name(style);
        let declared = named || style.get("transition-duration").is_some();
        needs_transition_order |= declared;
        // 旧声明已移除时仍要处理取消，伪元素的宿主也可能没有任何动画声明。
        // 即便未设置 duration，正延迟的离散 display 过渡也会影响后代可见性判定。
        if !named && !running.contains(&node) && !pseudos.contains(&node) {
            if declared {
                let old = before.get(&node).and_then(Option::as_deref);
                if idle_transition(style, old, has_starting_style) {
                    continue;
                }
            } else if style.get("transition-delay").is_none()
                || ![PseudoElement::Before, PseudoElement::After]
                    .into_iter()
                    .any(|part| {
                        before_pseudo.contains_key(&(node, part))
                            || after.cascaded_pseudo_map().contains_key(&(node, part))
                    })
            {
                continue;
            }
        }
        // 宿主和伪元素可能分别上报同一个节点。同深度的事件保留首次出现的顺序。
        if seen.insert(node) {
            ordered.push(node);
        }
    }
    if ordered.len() > 1 && needs_transition_order {
        ordered.sort_by_cached_key(|&node| {
            let mut depth = 0;
            let mut ancestor = dom.flat_parent(node);
            while let Some(id) = ancestor {
                depth += 1;
                ancestor = dom.flat_parent(id);
            }
            (depth, dom_depth(dom, node))
        });
    }
    ordered
}

impl AnimationStore {
    /// Takes the events queued since they were last taken.
    pub(crate) fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    /// Whether any event waits to be taken.
    pub(crate) fn has_events(&self) -> bool {
        !self.events.is_empty() || !self.disconnected_events.is_empty()
    }

    pub(crate) fn take_disconnected_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.disconnected_events)
    }

    pub(crate) fn disconnect(
        &mut self,
        mut includes: impl FnMut(NodeId) -> bool,
    ) -> Vec<(u32, f64)> {
        let now = self.now;
        let mut cancelled = Vec::new();
        let events = &mut self.disconnected_events;
        let targets = &mut self.disconnected_targets;
        self.running.retain(|running| {
            if running.is_script() || !includes(running.node) {
                return true;
            }
            if !running.is_transition() {
                targets.insert(running.node);
            }
            if running.state != PlayState::Idle && running.state != PlayState::Finished {
                let time = running.time(now);
                cancelled.push((running.id, time));
                let mut object_event = running.event(EventKind::Cancel, 0., now);
                object_event.script = true;
                events.push(object_event);
                let announce_cancel = if running.is_transition() {
                    running.begun
                } else {
                    running.announced
                };
                if announce_cancel {
                    events.push(running.event(running.cancelled(), running.active_at(time), now));
                }
            }
            false
        });
        cancelled
    }

    pub(crate) fn has_css_animations(&self) -> bool {
        self.running.iter().any(|running| !running.is_script())
    }

    pub(crate) fn take_reconnected(&mut self, dom: &Dom) -> Vec<NodeId> {
        std::mem::take(&mut self.disconnected_targets)
            .into_iter()
            .filter(|node| dom.is_connected(*node))
            .collect()
    }

    /// Whether the store holds nothing at all.
    pub(crate) fn is_empty(&self) -> bool {
        self.running.is_empty()
    }

    /// The nodes something runs on, one of them as many times as there are things running on it.
    pub(crate) fn nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.running.iter().map(|r| r.node)
    }

    /// How many nodes restyles have looked at: only the ones they restyled.
    #[cfg(test)]
    pub(crate) fn examined(&self) -> usize {
        self.examined
    }

    /// The animation `id`, if the store still holds it.
    pub(crate) fn find(&self, id: u32) -> Option<&Running> {
        self.running.iter().find(|r| r.id == id)
    }

    pub(crate) fn find_mut(&mut self, id: u32) -> Option<&mut Running> {
        self.running.iter_mut().find(|r| r.id == id)
    }

    /// The animations on `node` (or its subtree when `subtree` is true), or across the entire
    /// connected document when `node` is `None`, sorted in Web Animations composite order:
    /// CSS transitions -> CSS animations -> script animations.
    pub(crate) fn of_node_ordered(
        &self,
        dom: &Dom,
        node: Option<NodeId>,
        subtree: bool,
    ) -> Vec<u32> {
        let mut matching: Vec<&Running> = self
            .running
            .iter()
            .filter(|r| {
                let target_ok = match node {
                    Some(root) if subtree => dom.contains(root, r.node),
                    Some(root) => r.node == root,
                    None => dom.is_connected(r.node),
                };
                target_ok
                    && (matches!(r.state, PlayState::Running | PlayState::Paused)
                        || r.values(self.now, &self.registered).is_some())
            })
            .collect();
        let pseudo_rank = |p: Option<PseudoElement>| match p {
            None => 0u8,
            Some(PseudoElement::Before) => 1,
            Some(PseudoElement::After) => 2,
            Some(_) => 3,
        };
        matching.sort_by(|a, b| {
            a.layer().cmp(&b.layer()).then_with(|| {
                if a.layer() < 2 {
                    dom.order(a.node, b.node)
                        .then_with(|| pseudo_rank(a.pseudo).cmp(&pseudo_rank(b.pseudo)))
                        .then_with(|| a.list_index().cmp(&b.list_index()))
                        .then_with(|| a.id.cmp(&b.id))
                } else {
                    a.id.cmp(&b.id)
                }
            })
        });
        matching.into_iter().map(|r| r.id).collect()
    }

    /// Whether something is still moving that is worth a frame: on a node `visible` says is
    /// drawn, or a script's animation that ends and so must be let to. A spinner that left the
    /// document, or is under `display: none`, does not keep frames coming.
    pub(crate) fn is_animating(&self, visible: impl Fn(NodeId) -> bool) -> bool {
        self.running.iter().any(|r| {
            !r.is_scroll_driven()
                && ((r.state == PlayState::Running
                    && r.rate != 0.
                    && (visible(r.node)
                        || (r.is_script() && r.timing.iterations.is_finite())
                        || r.is_over(self.now)))
                    || (r.state == PlayState::Paused
                        && !r.is_script()
                        && !r.is_transition()
                        && !r.announced
                        && r.time(self.now) >= r.timing.delay
                        && visible(r.node)))
        })
    }

    /// Allocates a unique animation id without inserting a running entry (for targetless
    /// `new Animation()`).
    pub(crate) fn reserve_id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id
    }

    fn push(
        &mut self,
        node: NodeId,
        pseudo: Option<PseudoElement>,
        drives: Drives,
        timing: Timing,
        base: Arc<Style>,
    ) -> u32 {
        self.next_id += 1;
        self.running.push(Running {
            id: self.next_id,
            node,
            pseudo,
            drives,
            timing,
            start: None,
            offset: 0.,
            hold: None,
            rate: 1.,
            state: PlayState::Running,
            base,
            begun: false,
            announced: false,
            iteration: 0.,
        });
        self.next_id
    }

    /// A script's `element.animate()`.
    pub(crate) fn start_script(
        &mut self,
        node: NodeId,
        raw: Arc<Keyframes>,
        base: Arc<Style>,
        parent: Option<&Style>,
        surroundings: &Surroundings,
        timing: Timing,
    ) -> u32 {
        let keyframes = raw.in_context(&base, parent, surroundings);
        self.push(node, None, Drives::Script { raw, keyframes }, timing, base)
    }

    /// Creates a script animation in `Idle` state (for `new Animation(effect, timeline)`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_script_idle(
        &mut self,
        node: NodeId,
        pseudo: Option<PseudoElement>,
        raw: Arc<Keyframes>,
        base: Arc<Style>,
        parent: Option<&Style>,
        surroundings: &Surroundings,
        timing: Timing,
    ) -> u32 {
        let keyframes = raw.in_context(&base, parent, surroundings);
        let id = self.push(
            node,
            pseudo,
            Drives::Script { raw, keyframes },
            timing,
            base,
        );
        if let Some(r) = self.find_mut(id) {
            r.state = PlayState::Idle;
        }
        id
    }

    fn start_transition(
        &mut self,
        target: (NodeId, Option<PseudoElement>),
        property: &str,
        ends: (&str, &str),
        timing: Timing,
        allow_discrete: bool,
        allow_keywords: bool,
    ) {
        let drives = Drives::Transition {
            property: property.to_owned(),
            from: ends.0.to_owned(),
            to: ends.1.to_owned(),
            allow_discrete,
            allow_keywords,
        };
        self.push(target.0, target.1, drives, timing, Arc::default());
    }

    /// Stops `id` where it is: what `cancel()` and a style that no longer asks for it do. A
    /// script's animation stays, idle, to be played again; any other goes.
    pub(crate) fn cancel(&mut self, id: u32) {
        let now = self.now;
        let Some(at) = self.running.iter().position(|r| r.id == id) else {
            return;
        };
        let r = &mut self.running[at];
        if r.state == PlayState::Idle {
            return;
        }
        let emit_event = if r.is_script() {
            true
        } else if r.is_transition() {
            r.begun && r.state != PlayState::Finished
        } else {
            r.announced && r.state != PlayState::Finished
        };
        let event = emit_event.then(|| r.event(r.cancelled(), r.active_at(r.time(now)), now));
        if r.is_script() {
            (r.state, r.hold, r.start, r.offset) = (PlayState::Idle, None, None, 0.);
            r.announced = false;
        } else {
            self.running.remove(at);
        }
        if let Some(event) = event {
            self.events.push(event);
        }
    }

    /// Forgets the animations of nodes that are gone. No one is told, bar whoever waits on
    /// `finished`, who hears that it was cancelled.
    pub(crate) fn forget(&mut self, ids: &[NodeId]) {
        let now = self.now;
        self.disconnected_targets.retain(|node| !ids.contains(node));
        self.disconnected_events
            .retain(|event| event.script || !ids.contains(&event.node));
        let (gone, kept): (Vec<Running>, Vec<Running>) = std::mem::take(&mut self.running)
            .into_iter()
            .partition(|r| ids.contains(&r.node));
        self.running = kept;
        self.events.extend(gone.iter().map(|r| Event {
            silent: true,
            ..r.event(r.cancelled(), 0., now)
        }));
    }

    /// Lets go of the script animations that are over, or cancelled, and nothing holds the
    /// object of any more.
    pub(crate) fn release_finished(&mut self, held: impl Fn(u32) -> bool) {
        self.running.retain(|r| {
            // A finished one whose fill holds the value is part of the style until it is
            // replaced or cancelled, whether or not anything holds its object.
            let holds = r.state == PlayState::Finished
                && matches!(r.timing.fill, Fill::Forwards | Fill::Both);
            let gone =
                matches!(r.state, PlayState::Finished | PlayState::Idle) && !holds && !held(r.id);
            !gone
        });
    }

    /// Advances everything to `now`: gives what has no place on the timeline its place, queues
    /// the events this frame crosses, and lets go of what finished. What a style made on a node
    /// `connected` does not know is dropped without a word.
    pub(crate) fn advance(&mut self, now: f64, connected: impl Fn(NodeId) -> bool) {
        self.now = now;
        // A script's animation goes on in a tree of its own; a style's does not outlive its
        // element's place in the document.
        let (kept, gone): (Vec<Running>, Vec<Running>) = std::mem::take(&mut self.running)
            .into_iter()
            .partition(|r| r.is_script() || connected(r.node));
        self.running = kept;
        self.events.extend(gone.iter().map(|r| Event {
            silent: true,
            ..r.event(r.cancelled(), 0., now)
        }));
        let mut ended = Vec::new();
        for r in &mut self.running {
            let paused_start = r.state == PlayState::Paused
                && !r.is_script()
                && !r.is_transition()
                && !r.announced
                && r.time(now) >= r.timing.delay;
            if (r.state != PlayState::Running && !paused_start) || r.is_scroll_driven() {
                continue;
            }
            if !paused_start && r.start.is_none() {
                r.start = Some(now);
                if !std::mem::replace(&mut r.begun, true) && r.is_transition() {
                    self.events
                        .push(r.event(EventKind::TransitionRun, r.head_start(), now));
                }
            }
            if !r.announced && r.time(now) >= r.timing.delay {
                r.announced = true;
                // Anchor the starting iteration on first active entry so negative delays do not
                // synthesize historical `animationiteration` events before the animation started.
                r.iteration = r.iteration_at(now);
                let kind = if r.is_transition() {
                    EventKind::TransitionStart
                } else {
                    EventKind::AnimationStart
                };
                if !r.is_script() {
                    self.events.push(r.event(kind, r.head_start(), now));
                }
            }
            if paused_start {
                continue;
            }
            if r.is_over(now) {
                ended.push(r.id);
            } else if !r.is_transition() && !r.is_script() {
                // Per CSS Animations §6.2, advancing across multiple iterations within a single
                // frame emits at most one `animationiteration` event for the latest reached
                // iteration (also preventing OOM/infinite loops on sub-millisecond durations).
                let at = r.iteration_at(now);
                if at > r.iteration {
                    r.iteration = at;
                    let elapsed = at * r.timing.duration;
                    self.events
                        .push(r.event(EventKind::AnimationIteration, elapsed, now));
                }
            }
        }
        for id in ended {
            self.end(id);
        }
    }

    /// `id` got to its end: its event, and out of the store unless something keeps its effect —
    /// a script's animation, a fill that holds the last frame.
    fn end(&mut self, id: u32) {
        self.end_inner(id, false);
    }

    fn end_inner(&mut self, id: u32, keep_for_script: bool) {
        let now = self.now;
        let Some(at) = self.running.iter().position(|r| r.id == id) else {
            return;
        };
        let r = &mut self.running[at];
        let end = if r.rate < 0. { 0. } else { r.timing.end() };
        let elapsed = if r.rate < 0. { 0. } else { r.timing.active() };
        let mut event = r.event(r.ending(), elapsed, now);
        event.time = end;
        let keeps =
            keep_for_script || r.is_script() || (!r.is_transition() && r.timing.fill.holds_after());
        if keeps {
            (r.hold, r.start, r.state) = (Some(end), None, PlayState::Finished);
        } else {
            self.running.remove(at);
        }
        self.events.push(event);
    }

    /// The style of every node an animation drives at `now`, over what `base` gives it.
    pub(crate) fn styles(
        &self,
        now: f64,
        base: impl Fn(NodeId) -> Option<Arc<Style>>,
    ) -> HashMap<NodeId, Arc<Style>> {
        let mut nodes: Vec<NodeId> = self
            .running
            .iter()
            .filter(|r| r.pseudo.is_none())
            .map(|r| r.node)
            .collect();
        nodes.sort_unstable();
        nodes.dedup();
        let mut out = HashMap::new();
        for node in nodes {
            let Some(base) = base(node) else { continue };
            if let Some(mut animated) = self.animated(node, now) {
                join_position_axes(&base, &mut animated);
                let mut style = (*base).clone();
                style.extend(animated);
                out.insert(node, Arc::new(style));
            }
        }
        out
    }

    /// The style of every pseudo-element an animation drives at `now`, over what `base` gives it.
    pub(crate) fn pseudo_styles(
        &self,
        now: f64,
        base: impl Fn(NodeId, PseudoElement) -> Option<Arc<Style>>,
    ) -> HashMap<(NodeId, PseudoElement), Arc<Style>> {
        let mut targets: Vec<(NodeId, PseudoElement)> = self
            .running
            .iter()
            .filter_map(|r| r.pseudo.map(|part| (r.node, part)))
            .collect();
        targets.sort_unstable();
        targets.dedup();
        let mut out = HashMap::new();
        for (node, part) in targets {
            let Some(base) = base(node, part) else {
                continue;
            };
            if let Some(mut animated) = self.animated_pseudo(node, part, now) {
                join_position_axes(&base, &mut animated);
                let mut style = (*base).clone();
                style.extend(animated);
                out.insert((node, part), Arc::new(style));
            }
        }
        out
    }

    /// What the animations on `node` make of its properties at `now`, and only those; `None`
    /// when none of them applies anything.
    pub(crate) fn animated(&self, node: NodeId, now: f64) -> Option<Style> {
        self.animated_target((node, None), now)
    }

    /// What the animations on `(node, part)` make of its properties at `now`.
    pub(crate) fn animated_pseudo(
        &self,
        node: NodeId,
        part: PseudoElement,
        now: f64,
    ) -> Option<Style> {
        self.animated_target((node, Some(part)), now)
    }

    fn animated_target(&self, target: (NodeId, Option<PseudoElement>), now: f64) -> Option<Style> {
        let mut running: Vec<&Running> = self
            .running
            .iter()
            .filter(|r| (r.node, r.pseudo) == target)
            .collect();
        running.sort_by_key(|r| (r.layer(), r.list_index(), r.id));
        let mut style: Option<Style> = None;
        let registered = &self.registered;
        for values in running.iter().filter_map(|r| r.values(now, registered)) {
            style.get_or_insert_with(Style::new).extend(values);
        }
        style
    }

    /// Starts and stops the transitions and animations the cascade now asks for of `nodes`,
    /// the ones it restyled, given what it said before. Covers both the elements themselves and
    /// their `::before` / `::after` generated pseudo-elements.
    pub(crate) fn restart(
        &mut self,
        dom: &Dom,
        styler: &Styler,
        (before, before_pseudo, after): RestartInputs<'_>,
        nodes: &[NodeId],
        parent: &dyn Fn(NodeId) -> Option<Arc<Style>>,
    ) {
        self.examined += nodes.len();
        if !styler.properties.is_empty() || !self.registered.is_empty() {
            self.registered.clear();
            for (name, prop) in &styler.properties {
                self.registered.insert(name.clone(), prop.syntax.clone());
            }
        }
        if nodes.is_empty() {
            return;
        }
        let running_nodes: HashSet<NodeId> =
            self.running.iter().map(|running| running.node).collect();
        let pseudo_nodes = pseudo_restart_hosts(
            (before, before_pseudo, after),
            nodes,
            &self.running,
            &running_nodes,
            styler.has_starting_style,
        );
        let ordered = restart_candidates(
            dom,
            (before, before_pseudo, after),
            nodes,
            &running_nodes,
            &pseudo_nodes,
            styler.has_starting_style,
        );
        if ordered.is_empty() {
            return;
        }
        let root = after.cascaded_ref(dom.html);
        let root_font = font_size_of(root.map(Arc::as_ref));
        let root = root.cloned().unwrap_or_default();
        let drives_display = |running: &Running| {
            running.pseudo.is_none()
                && match &running.drives {
                    Drives::Transition { property, .. } => property == "display",
                    Drives::Animation { keyframes, .. } | Drives::Script { keyframes, .. } => {
                        keyframes.declarations().any(|decl| decl.name == "display")
                    }
                }
        };
        let mut display_running: Vec<&Running> = self
            .running
            .iter()
            .filter(|running| drives_display(running))
            .collect();
        display_running.sort_by_key(|running| (running.layer(), running.list_index(), running.id));
        let display_targets: std::collections::HashSet<NodeId> =
            display_running.iter().map(|running| running.node).collect();
        let mut old_display = HashMap::new();
        for running in display_running {
            if let Some(value) = running
                .values(self.now, &self.registered)
                .and_then(|style| style.get("display").cloned())
            {
                old_display.insert(running.node, value);
            }
        }
        let mut uncertain_display = display_targets;
        let hidden_ancestor =
            |node: NodeId, old: bool, uncertain: &std::collections::HashSet<NodeId>| {
                let mut ancestor = dom.flat_parent(node);
                while let Some(id) = ancestor {
                    if !old && uncertain.contains(&id) {
                        return None;
                    }
                    let base = if old {
                        before
                            .get(&id)
                            .map(Option::as_deref)
                            .unwrap_or_else(|| after.cascaded_ref(id).map(Arc::as_ref))
                    } else {
                        after.cascaded_ref(id).map(Arc::as_ref)
                    };
                    let display = if old { old_display.get(&id) } else { None }
                        .or_else(|| base.and_then(|style| style.get("display")));
                    if display.is_some_and(|value| value.trim().eq_ignore_ascii_case("none")) {
                        return Some(true);
                    }
                    ancestor = dom.flat_parent(id);
                }
                Some(false)
            };
        for node in ordered {
            let Some(base) = after.cascaded_ref(node) else {
                continue;
            };
            if running_nodes.contains(&node) {
                let mut script_context = None;
                for r in &mut self.running {
                    if r.node == node
                        && r.pseudo.is_none()
                        && let Drives::Script { raw, keyframes } = &mut r.drives
                    {
                        let (parent_style, surroundings) =
                            script_context.get_or_insert_with(|| {
                                let viewport = after.frame_viewport(dom, node);
                                (
                                    parent(node),
                                    Surroundings::new(styler, Arc::clone(&root), viewport),
                                )
                            });
                        r.base = base.clone();
                        *keyframes = raw.in_context(base, parent_style.as_deref(), surroundings);
                    }
                }
            }
            let own_hidden = base
                .get("display")
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("none"));
            let visibly_animated = old_display
                .get(&node)
                .is_some_and(|value| !value.trim().eq_ignore_ascii_case("none"));
            let display_change = base.get("transition-behavior").is_some()
                && before
                    .get(&node)
                    .and_then(Option::as_deref)
                    .is_some_and(|old| old.get("display") != base.get("display"))
                && transitions(base)
                    .iter()
                    .rfind(|(property, _, _)| property == "display" || property == "all")
                    .is_some_and(|(_, timing, discrete)| {
                        *discrete && timing.duration.max(0.) + timing.delay > 0.
                    });
            let display_exit = own_hidden
                && display_change
                && before
                    .get(&node)
                    .and_then(Option::as_deref)
                    .is_some_and(|old| {
                        old.get("display")
                            .is_none_or(|value| !value.trim().eq_ignore_ascii_case("none"))
                    });
            let may_animate_display = base
                .get("animation-name")
                .is_some_and(|name| name.trim() != "none")
                && animations(base).iter().any(|animation| {
                    styler.keyframes(&animation.name).is_some_and(|keyframes| {
                        keyframes.declarations().any(|decl| decl.name == "display")
                    })
                });
            if display_change || may_animate_display {
                uncertain_display.insert(node);
            }
            let ancestor_state = hidden_ancestor(node, false, &uncertain_display);
            let ancestor_hidden = ancestor_state == Some(true);
            if ancestor_hidden
                || (ancestor_state.is_some()
                    && own_hidden
                    && !visibly_animated
                    && !display_exit
                    && !may_animate_display)
            {
                let gone: Vec<u32> = self
                    .running
                    .iter()
                    .filter(|r| {
                        r.node == node && !r.is_script() && (ancestor_hidden || r.is_transition())
                    })
                    .map(|r| r.id)
                    .collect();
                for id in gone {
                    self.cancel(id);
                }
                continue;
            }
            if running_nodes.contains(&node) || base.get("transition-duration").is_some() {
                self.restart_transitions(
                    dom,
                    styler,
                    (node, None),
                    base,
                    before.get(&node).and_then(Option::as_deref),
                    before,
                    after,
                    root_font,
                    ancestor_state.is_some()
                        && hidden_ancestor(node, true, &uncertain_display).unwrap_or(false),
                );
            }
            if running_nodes.contains(&node)
                || base
                    .get("animation-name")
                    .is_some_and(|n| n.trim() != "none")
            {
                let parent_style = parent(node);
                let viewport = after.frame_viewport(dom, node);
                let surroundings = Surroundings::new(styler, Arc::clone(&root), viewport);
                self.restart_animations(
                    styler,
                    (node, None),
                    base,
                    parent_style.as_deref(),
                    &surroundings,
                );
            }
            if pseudo_nodes.contains(&node) {
                for part in [PseudoElement::Before, PseudoElement::After] {
                    self.restart_pseudo(
                        dom,
                        styler,
                        node,
                        part,
                        base,
                        before,
                        before_pseudo,
                        after,
                        root_font,
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn restart_pseudo(
        &mut self,
        dom: &Dom,
        styler: &Styler,
        node: NodeId,
        part: PseudoElement,
        host_base: &Arc<Style>,
        before: &HashMap<NodeId, Option<Arc<Style>>>,
        before_pseudo: &HashMap<(NodeId, PseudoElement), PseudoBox>,
        after: &Computed,
        root_font: f32,
    ) {
        let target = (node, Some(part));
        let Some(pbase) = after.cascaded_pseudo(node, part) else {
            let gone: Vec<u32> = self
                .running
                .iter()
                .filter(|r| (r.node, r.pseudo) == target)
                .map(|r| r.id)
                .collect();
            for id in gone {
                self.cancel(id);
            }
            return;
        };
        let prev = before_pseudo.get(&(node, part)).map(|b| &*b.style);
        self.restart_transitions(
            dom, styler, target, &pbase, prev, before, after, root_font, false,
        );
        let root = after.cascaded_ref(dom.html).cloned().unwrap_or_default();
        let surroundings = Surroundings::new(styler, root, after.frame_viewport(dom, node));
        self.restart_animations(styler, target, &pbase, Some(host_base), &surroundings);
    }

    #[allow(clippy::too_many_arguments)]
    fn restart_transitions(
        &mut self,
        dom: &Dom,
        styler: &Styler,
        target: (NodeId, Option<PseudoElement>),
        base: &Style,
        previous: Option<&Style>,
        before_map: &HashMap<NodeId, Option<Arc<Style>>>,
        after: &Computed,
        root_font: f32,
        previously_hidden: bool,
    ) {
        let has_running = self
            .running
            .iter()
            .any(|r| (r.node, r.pseudo) == target && r.is_transition());
        if !has_running
            && (base.get("transition-duration").is_none()
                || (previous.is_none() && (target.1.is_some() || !styler.has_starting_style)))
        {
            return;
        }
        let allow_keywords = base
            .get("interpolate-size")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("allow-keywords"));
        let wanted = transitions(base);
        if has_running {
            let covered =
                |property: &str| wanted.iter().any(|(p, _, _)| p == property || p == "all");
            let stale: Vec<u32> = self
                .running
                .iter()
                .filter(|r| (r.node, r.pseudo) == target && r.is_transition() && !covered(r.name()))
                .map(|r| r.id)
                .collect();
            for id in stale {
                self.cancel(id);
            }
        } else if !wanted
            .iter()
            .any(|(_, timing, _)| timing.duration.max(0.) + timing.delay > 0.)
        {
            return;
        }
        // A newly appearing element (first style or `display: none` -> visible) uses
        // `@starting-style` as its before-change style when any `@starting-style` rules exist.
        let starting_prev;
        let previous =
            if target.1.is_none() && (previously_hidden || needs_starting_style(previous, base)) {
                if !styler.has_starting_style {
                    return;
                }
                starting_prev = Some(starting_style_of(dom, styler, target.0));
                starting_prev.as_ref()
            } else {
                previous
            };
        // A node new to the document does not transition into it without `@starting-style`.
        let Some(previous) = previous else { return };
        // `all` moves whatever changed; a list moves the properties it names.
        let mut properties: Vec<&str> = wanted
            .iter()
            .map(|(p, _, _)| p.as_str())
            .filter(|p| *p != "all")
            .collect();
        if wanted.iter().any(|(p, _, _)| p == "all") {
            let font_changed = previous.get("font-size") != base.get("font-size");
            // 两边都存在的属性只比较一次。先排除未变值，再查询简写展开表。
            let changed = base
                .plain_iter()
                .filter(|&(p, value)| {
                    previous.get(p) != Some(value)
                        || (font_changed && has_font_relative_unit(value))
                })
                .map(|(p, _)| p);
            let removed = previous
                .plain_iter()
                .map(|(p, _)| p)
                .filter(|p| base.get(*p).is_none());
            properties.extend(
                changed
                    .chain(removed)
                    .filter(|p| *p != "font" && shorthand_expansion(p).is_none())
                    .map(String::as_str),
            );
        }
        properties.sort_unstable();
        properties.dedup();
        for property in properties {
            if is_not_animatable(property) {
                continue;
            }
            // The last entry that names it (or `all`) is the one that applies.
            let Some((_, timing, allow_discrete)) =
                wanted.iter().rfind(|(p, _, _)| p == property || p == "all")
            else {
                continue;
            };
            // CSS Transitions 1 §3: do not start a transition when the computed value changed
            // because it is inherited (directly, or indirectly via inherited `font-size` on an
            // `em`-based length) from an ancestor currently transitioning that property.
            if target.1.is_none()
                && self.suppressed_by_ancestor_transition(
                    dom, target.0, property, previous, base, before_map, after,
                )
            {
                continue;
            }
            let ends = (
                resolved_transition_value(previous, property, root_font),
                resolved_transition_value(base, property, root_font),
            );
            if let (Some(from), Some(to)) = ends {
                self.restart_transition(
                    target,
                    property,
                    (from.as_ref(), to.as_ref()),
                    timing,
                    *allow_discrete,
                    allow_keywords,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn suppressed_by_ancestor_transition(
        &self,
        dom: &Dom,
        node: NodeId,
        property: &str,
        previous: &Style,
        base: &Style,
        before_map: &HashMap<NodeId, Option<Arc<Style>>>,
        after: &Computed,
    ) -> bool {
        let has_anc = |prop: &str| {
            self.running.iter().any(|r| {
                r.node != node
                    && r.pseudo.is_none()
                    && matches!(&r.drives, Drives::Transition { property: p, .. } if p == prop)
            })
        };
        let anc_running = |anc: NodeId, prop: &str| {
            self.running.iter().any(|r| {
                r.node == anc
                    && r.pseudo.is_none()
                    && matches!(&r.drives, Drives::Transition { property: p, .. } if p == prop)
            })
        };
        if has_anc(property)
            && inherits_transitioning_property(dom, node, property, before_map, after, anc_running)
        {
            return true;
        }
        // Indirectly inherited via an ancestor's transitioning `font-size` (e.g. `em` length).
        if property != "font-size"
            && previous.get(property) == base.get(property)
            && base
                .get(property)
                .is_some_and(|v| has_font_relative_unit(v))
            && has_anc("font-size")
            && inherits_transitioning_property(
                dom,
                node,
                "font-size",
                before_map,
                after,
                anc_running,
            )
        {
            return true;
        }
        false
    }

    /// The transition of `property` on `target`, its place in the store, where it is heading and
    /// the value it shows now.
    fn transition_of(
        &self,
        target: (NodeId, Option<PseudoElement>),
        property: &str,
    ) -> Option<(u32, String, Option<String>)> {
        self.running.iter().find_map(|r| match &r.drives {
            Drives::Transition {
                property: p, to, ..
            } if (r.node, r.pseudo) == target && p == property => Some((
                r.id,
                to.clone(),
                r.values(self.now, &self.registered)
                    .and_then(|s| s.get(property).cloned()),
            )),
            _ => None,
        })
    }

    fn restart_transition(
        &mut self,
        target: (NodeId, Option<PseudoElement>),
        property: &str,
        (from, to): (&str, &str),
        timing: &Timing,
        allow_discrete: bool,
        allow_keywords: bool,
    ) {
        if is_not_animatable(property) {
            return;
        }
        let going = self.transition_of(target, property);
        if going.as_ref().is_some_and(|(_, heading, _)| heading == to) {
            return;
        }
        if timing.duration.max(0.) + timing.delay <= 0. {
            if let Some((id, ..)) = going {
                self.cancel(id);
            }
            return;
        }
        let from = match going {
            // Interrupted: the new one starts from the value the old one shows.
            Some((id, _, shown)) => {
                self.cancel(id);
                shown.unwrap_or_else(|| from.to_owned())
            }
            None => from.to_owned(),
        };
        if can_interpolate_property_ex(property, &from, to, allow_keywords)
            || (allow_discrete && from.trim() != to.trim())
        {
            self.start_transition(
                target,
                property,
                (&from, to),
                timing.clone(),
                allow_discrete,
                allow_keywords,
            );
        }
    }

    fn restart_animations(
        &mut self,
        styler: &Styler,
        target: (NodeId, Option<PseudoElement>),
        base: &Arc<Style>,
        parent: Option<&Style>,
        surroundings: &Surroundings,
    ) {
        let has_running = self
            .running
            .iter()
            .any(|r| (r.node, r.pseudo) == target && matches!(r.drives, Drives::Animation { .. }));
        if !has_running
            && base
                .get("animation-name")
                .is_none_or(|n| n.trim() == "none")
        {
            return;
        }
        let wanted = animations(base);
        if has_running {
            let gone: Vec<u32> = self
                .running
                .iter()
                .filter(|r| {
                    (r.node, r.pseudo) == target
                        && matches!(&r.drives, Drives::Animation { name, .. } if !wanted.iter().any(|w| w.name == *name))
                })
                .map(|r| r.id)
                .collect();
            for id in gone {
                self.cancel(id);
            }
        }
        for (
            list_index,
            CssAnimation {
                name,
                mut timing,
                interval,
                paused,
                timeline,
            },
        ) in wanted.into_iter().enumerate()
        {
            let running = self.running.iter_mut().find(|r| {
                (r.node, r.pseudo) == target
                    && matches!(&r.drives, Drives::Animation { name: n, .. } if *n == name)
            });
            let rule = styler.keyframes(&name);
            // The values it moves between are of the element as it is now, in the window as it is.
            let running = running.map(|r| {
                if let Drives::Animation {
                    keyframes,
                    list_index: slot_idx,
                    ..
                } = &mut r.drives
                {
                    *slot_idx = list_index;
                    if let Some(rule) = &rule {
                        *keyframes = rule.in_context(base, parent, surroundings);
                    }
                }
                &*r
            });
            match running.map(|r| (r.id, r.state)) {
                Some((id, PlayState::Running)) if paused => self.pause(id),
                Some((id, PlayState::Paused)) if !paused => self.play(id),
                Some(_) => {}
                None => {
                    let Some(rule) = rule else {
                        continue;
                    };
                    let keyframes = rule.in_context(base, parent, surroundings);
                    if timeline.is_some() {
                        if timing.duration <= 0. {
                            timing.duration = 1000.;
                        }
                        timing.fill = Fill::Both;
                    }
                    let drives = Drives::Animation {
                        name,
                        keyframes,
                        interval,
                        timeline,
                        list_index,
                    };
                    let id = self.push(target.0, target.1, drives, timing, base.clone());
                    if timeline.is_some()
                        && let Some(r) = self.find_mut(id)
                    {
                        r.hold = Some(0.);
                    }
                    if paused {
                        self.pause(id);
                    }
                }
            }
        }
    }

    /// Active scroll-driven animations for layout-side evaluation against scroll container extents.
    pub(crate) fn scroll_animations(&self) -> Vec<ScrollAnimSpec> {
        self.running
            .iter()
            .filter(|r| r.state != PlayState::Idle)
            .filter_map(|r| match &r.drives {
                Drives::Animation {
                    keyframes,
                    interval,
                    timeline: Some(timeline),
                    ..
                } => Some(ScrollAnimSpec {
                    node: r.node,
                    timeline: *timeline,
                    keyframes: keyframes.clone(),
                    interval: interval.clone(),
                    direction: r.timing.direction,
                    base: r.base.clone(),
                }),
                _ => None,
            })
            .collect()
    }

    /// Writes what `id` shows now into the style of its element: `commitStyles()`.
    pub(crate) fn committed(&self, id: u32) -> Option<(NodeId, Style)> {
        let r = self.find(id)?;
        Some((
            r.node,
            r.values(self.now, &self.registered).unwrap_or_default(),
        ))
    }
}

#[cfg(test)]
#[path = "animate_tests.rs"]
mod tests;

#[cfg(test)]
mod restart_tests;
