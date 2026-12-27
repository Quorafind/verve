//! The GPUI element that draws a page: it fills its parent, puts the page's hitboxes into the
//! frame with their cursors, replays the [plan](crate::plan) of the display list, and turns the
//! wheel into a scroll ([`crate::wheel`]).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gpui::{
    App, Background, BorderStyle, Bounds, ContentMask, Corners, CursorStyle, Edges, Element,
    ElementId, ElementInputHandler, GlobalElementId, Hitbox, HitboxBehavior, Hsla,
    InspectorElementId, LayoutId, MouseDownEvent, MouseExitEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, RenderImage, ScrollEvent, StrikethroughStyle, Style, UnderlineStyle, Window,
    linear_color_stop, linear_gradient, point, px, size,
};
use verve_dom::{NodeId, Rect};
use verve_layout::{DecorationStyle, DisplayList, ImageKey, Rgba, VectorSpec, trace};

mod effects;
mod fast_path;

use crate::cursor;
use crate::dom_view::DomState;
use crate::effects_bake::{BorderImageSpec, ShadowSpec, StyledBorderSpec};
use crate::ime;
use crate::input;
use crate::masked;
use crate::pictures::Baked;
use crate::plan::{Command, Paint, Shape};
use crate::screenshot;
use crate::text_measurer::GpuiMeasurer;
use crate::wheel;

/// Frame-local immutable paint context threaded through `DomElement` command replay.
#[derive(Clone, Copy)]
pub(super) struct PaintCtx<'a> {
    pub list: &'a DisplayList,
    pub origin: gpui::Point<Pixels>,
    pub viewport: Rect,
}

/// The page of a window, drawn from the state it shares with its view.
pub(crate) struct DomElement {
    state: Rc<RefCell<DomState>>,
    preview: bool,
}

impl DomElement {
    /// Registers what the frame listens to: the pointer, the wheel and, when a field has the
    /// keyboard, the platform's text input.
    fn listen(
        &self,
        bounds: Bounds<Pixels>,
        surface: Option<gpui::HitboxId>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let origin = bounds.origin;
        {
            let mut state = self.state.borrow_mut();
            state.input.origin = origin;
            state.input.surface = surface;
        }
        let state = Rc::clone(&self.state);
        window.on_mouse_event(move |event: &gpui::FileDropEvent, phase, window, _| {
            if phase.bubble() && matches!(event, gpui::FileDropEvent::Exited) {
                crate::drop::left(&mut state.borrow_mut());
                window.refresh();
            }
        });
        let state = Rc::clone(&self.state);
        window.on_mouse_event(move |event: &ScrollEvent, phase, window, _| {
            if phase.bubble()
                && bounds.contains(&event.position)
                && surface.is_none_or(|id| id.should_handle_scroll(window))
            {
                wheel::turned(&state, event, origin, window);
            }
        });
        let state = Rc::clone(&self.state);
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase.bubble() {
                input::mouse_down(&state, event, bounds, window, cx);
            }
        });
        let state = Rc::clone(&self.state);
        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
            if phase.bubble() {
                input::mouse_up(&state, event, bounds, window, cx);
            }
        });
        let state = Rc::clone(&self.state);
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase.bubble() {
                input::mouse_move(&state, event, bounds, (window, cx));
            }
        });
        let state = Rc::clone(&self.state);
        window.on_mouse_event(move |event: &MouseExitEvent, phase, _, _| {
            if phase.bubble() {
                input::mouse_exit(&state, event);
            }
        });
        let (focus, bridge, editable) = {
            let state = self.state.borrow();
            let editable = (state.snapshot.as_ref()).is_some_and(ime::accepts_ime);
            (state.focus.clone(), state.ime.clone(), editable)
        };
        let paused = std::mem::take(&mut self.state.borrow_mut().ime_pause);
        if paused {
            // One frame without the handler; the next one registers it again.
            window.request_animation_frame();
        } else if let (Some(focus), Some(bridge), true) = (focus, bridge, editable) {
            window.handle_input(&focus, ElementInputHandler::new(bounds, bridge), cx);
        }
    }
}

impl DomElement {
    pub(crate) fn new(state: Rc<RefCell<DomState>>) -> Self {
        Self {
            state,
            preview: false,
        }
    }

    pub(crate) fn preview(state: Rc<RefCell<DomState>>) -> Self {
        Self {
            state,
            preview: true,
        }
    }
}

impl Element for DomElement {
    type RequestLayoutState = ();
    /// The hitboxes the page's cursors ask for, with the cursor of each.
    type PrepaintState = Vec<(Hitbox, CursorStyle)>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = gpui::relative(1.).into();
        style.size.height = gpui::relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        _: &mut App,
    ) -> Vec<(Hitbox, CursorStyle)> {
        let t_pre = crate::img_diag::enabled().then(Instant::now);
        let mut state = self.state.borrow_mut();
        if let Some(stats) = state.stats.as_mut() {
            stats.begin();
        }
        let viewport = (f32::from(bounds.size.width), f32::from(bounds.size.height));
        // A window that was resized does not keep a pop-up where it was.
        if std::mem::replace(&mut state.viewport, viewport) != viewport
            && (state.popup.take().is_some() | state.pick.take().is_some())
        {
            window.refresh();
        }
        // 宿主独占拖动手势。沿用原绘制计划，跳过所有文本与链接的光标命中框。
        if self.preview {
            return Vec::new();
        }
        // A wheel that is easing moves the prediction a frame at a time.
        if state.step_glides(std::time::Instant::now()) {
            window.request_animation_frame();
        }
        // 首张绘制清单到达前也需要识别覆盖在页面上的宿主浮层。
        let mut out: Vec<(Hitbox, CursorStyle)> = Vec::new();
        if !bounds.is_empty() {
            out.push((
                window.insert_hitbox(bounds, HitboxBehavior::Normal),
                CursorStyle::Arrow,
            ));
        }
        let t_plan = t_pre.map(|_| Instant::now());
        let Some(plan) = state.plan() else {
            return out;
        };
        let plan_ms = t_plan.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0);
        // Every hitbox of the page is one of the frame, so the topmost box under the pointer says
        // the cursor; an `auto` one is worked out from the page (a link is a hand).
        // A run of text goes in where it was painted, so a box painted after it covers it.
        // Start with one full-viewport Arrow hitbox so default-cursor containers that do not cover
        // any non-Arrow region below them do not each register a redundant GPUI hitbox.
        let mut texts = plan.texts.iter().peekable();
        let mut filter = CursorHitboxFilter::default();
        for (index, hitbox) in plan.hitboxes.iter().enumerate() {
            while let Some(text) = texts.next_if(|text| text.after <= index) {
                if let Some((_, shown)) = state.text_cursor(text.node) {
                    let at = in_window(bounds.origin, text.bounds).intersect(&bounds);
                    if !at.is_empty() {
                        let style = cursor::style(shown);
                        if filter.should_emit(bounds_f32(at), style) {
                            out.push((window.insert_hitbox(at, HitboxBehavior::Normal), style));
                        }
                    }
                }
            }
            let at = in_window(bounds.origin, hitbox.bounds).intersect(&bounds);
            if !at.is_empty() {
                let style = cursor::style(state.cursor_of(hitbox.node, hitbox.cursor));
                if filter.should_emit(bounds_f32(at), style) {
                    out.push((window.insert_hitbox(at, HitboxBehavior::Normal), style));
                }
            }
        }
        for text in texts {
            if let Some((_, shown)) = state.text_cursor(text.node) {
                let at = in_window(bounds.origin, text.bounds).intersect(&bounds);
                if !at.is_empty() {
                    let style = cursor::style(shown);
                    if filter.should_emit(bounds_f32(at), style) {
                        out.push((window.insert_hitbox(at, HitboxBehavior::Normal), style));
                    }
                }
            }
        }
        if let Some(t) = t_pre {
            crate::img_diag::reset_prepaint(
                t.elapsed().as_secs_f64() * 1000.0,
                plan_ms,
                out.len(),
                plan.commands.len(),
            );
        }
        out
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        hitboxes: &mut Vec<(Hitbox, CursorStyle)>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let t_paint = crate::img_diag::enabled().then(Instant::now);
        for (hitbox, style) in hitboxes.iter() {
            window.set_cursor_style(*style, hitbox);
        }
        let (list, plan) = {
            let mut state = self.state.borrow_mut();
            (state.list.clone(), state.plan())
        };
        crate::hooks::on_paint();
        let mut span = trace::span("shell", "shell.paint");
        if let (Some(list), Some(plan)) = (list, plan) {
            span.arg("commands", plan.commands.len() as u64);
            self.give_back_pictures(window);
            let viewport = Rect::new(
                0.,
                0.,
                f32::from(bounds.size.width),
                f32::from(bounds.size.height),
            );
            let ctx = PaintCtx {
                list: &list,
                origin: bounds.origin,
                viewport,
            };
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                self.paint_commands(&plan.commands, ctx, window, cx);
            });
            let t_end = t_paint.map(|_| Instant::now());
            self.state.borrow_mut().pictures.end_frame();
            if let Some(t) = t_end {
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                crate::img_diag::with_mut(|d| d.end_frame_ms = ms);
            }
            self.blink(&plan, window, cx);
        }
        if !self.preview {
            self.listen(
                bounds,
                hitboxes.first().map(|(surface, _)| surface.id),
                window,
                cx,
            );
        }
        drop(span);
        self.note_frame();
        if let Some(t) = t_paint {
            crate::img_diag::flush_frame(t.elapsed().as_secs_f64() * 1000.0);
        }
        if let Some(stats) = self.state.borrow_mut().stats.as_mut() {
            stats.end();
            // Stats want frames one after the other, not only when the page changes.
            window.request_animation_frame();
        }
    }
}

impl DomElement {
    /// Says in the trace how long after the frame before this one came: the vsync interval while
    /// the window is being drawn every frame.
    fn note_frame(&self) {
        if !trace::enabled() {
            return;
        }
        let now = Instant::now();
        let before = self.state.borrow_mut().last_frame.replace(now);
        if let Some(before) = before {
            let apart = u64::try_from((now - before).as_micros()).unwrap_or(u64::MAX);
            trace::instant("shell", "frame", &[("apart_us", apart)]);
        }
    }

    /// Paints again when the caret is due to flip, if the plan has one.
    fn blink(&self, plan: &crate::plan::Plan, window: &mut Window, cx: &mut App) {
        let has_caret = plan
            .commands
            .iter()
            .any(|command| matches!(command.shape, Shape::Caret { .. }));
        // A window that is not the active one does not blink: it would only repaint for nothing.
        if !has_caret
            || !window.is_window_active()
            || std::mem::replace(&mut self.state.borrow_mut().blink.waiting, true)
        {
            return;
        }
        let state = Rc::clone(&self.state);
        let wait = state.borrow().blink.until_flip(Instant::now());
        window
            .spawn(cx, async move |cx| {
                cx.background_executor().timer(wait).await;
                state.borrow_mut().blink.waiting = false;
                cx.update(|window, _| window.refresh()).ok();
            })
            .detach();
    }

    /// A caret, when it is in the shown half of its blink.
    fn caret(
        &self,
        bounds: Rect,
        color: Rgba,
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) {
        let shown = (self.state.borrow_mut().blink).visible(bounds, Instant::now());
        if shown {
            self.fill(bounds, [0.; 4], &Paint::Solid(color), list, origin, window);
        }
    }

    /// Gives the pictures that no list asks for any more back to GPUI's atlas.
    fn give_back_pictures(&self, window: &mut Window) {
        let retired = self.state.borrow_mut().pictures.take_retired();
        let count = retired.len();
        let t0 = (count > 0 && crate::img_diag::enabled()).then(Instant::now);
        for picture in retired {
            // An error is a picture GPUI never had.
            let _ = window.drop_image(picture);
        }
        if let Some(t) = t0 {
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            crate::img_diag::with_mut(|d| {
                d.drop_img_n += count;
                d.drop_img_ms += ms;
            });
        }
    }

    fn paint_command(
        &self,
        command: &Command,
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) {
        let mask = command.clip.map(|clip| ContentMask {
            bounds: in_window(origin, clip),
        });
        // Text, boxes and pictures are the many shapes of a page: the ones outside the window or
        // outside their own clip are not asked of the text system or uploaded to the atlas.
        if let Some(seen) = shape_seen(&command.shape)
            && !seen.is_some_and(|seen| self.shows(seen, command.clip, origin, window))
        {
            return;
        }
        window.with_content_mask(mask, |window| {
            self.paint_shape(&command.shape, list, origin, window);
        });
    }

    fn paint_shape(
        &self,
        shape: &Shape,
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) {
        match shape {
            Shape::Fill { .. }
            | Shape::EllipticalFill { .. }
            | Shape::BorderImage { .. }
            | Shape::Border { .. }
            | Shape::StyledBorder { .. }
            | Shape::Shadow { .. } => self.paint_box_shape(shape, list, origin, window),
            Shape::Glyphs {
                origin: at,
                size,
                color,
                glyphs,
                orientation,
                ..
            } => paint_glyphs(*at, *size, *color, glyphs, *orientation, origin, window),
            Shape::Decoration {
                bounds,
                color,
                style,
                through,
            } => paint_decoration(*bounds, *color, *style, *through, origin, window),
            Shape::Picture {
                bounds,
                visible,
                radii,
                image,
                frame,
                alpha,
            } => self.page_picture(
                *bounds,
                *visible,
                *radii,
                (*image, *frame as usize, *alpha, &list.vectors),
                origin,
                window,
            ),
            Shape::Video {
                bounds,
                visible,
                radii,
                node,
                alpha,
            } => self.video_picture(*bounds, *visible, *radii, (*node, *alpha), origin, window),
            Shape::Caret { bounds, color } => self.caret(*bounds, *color, list, origin, window),
            Shape::TransformBegin(_)
            | Shape::TransformEnd
            | Shape::BlendBegin(_)
            | Shape::BlendEnd
            | Shape::FilterBegin { .. }
            | Shape::FilterEnd
            | Shape::BackdropFilter { .. }
            | Shape::MaskBegin(_)
            | Shape::MaskEnd
            | Shape::TextClipBegin(_)
            | Shape::TextClipEnd
            | Shape::RoundedClipBegin { .. }
            | Shape::RoundedClipEnd
            | Shape::OpacityBegin(_)
            | Shape::OpacityEnd => {}
        }
    }

    fn paint_box_shape(
        &self,
        shape: &Shape,
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) {
        match shape {
            Shape::Fill {
                bounds,
                radii,
                paint,
            } => self.fill(*bounds, *radii, paint, list, origin, window),
            Shape::EllipticalFill {
                bounds,
                radii_x,
                radii_y,
                paint,
            } => self.paint_elliptical_fill(
                *bounds,
                (*radii_x, *radii_y),
                paint,
                list,
                origin,
                window,
            ),
            Shape::BorderImage {
                bounds,
                widths,
                paint,
                slice,
                fill_center,
                repeat,
            } => {
                let spec = BorderImageSpec {
                    bounds: *bounds,
                    widths: *widths,
                    paint,
                    slice: *slice,
                    fill_center: *fill_center,
                    repeat: *repeat,
                };
                self.paint_baked_border_image(spec, list, origin, window);
            }
            Shape::Border {
                bounds,
                radii,
                widths,
                color,
                dashed,
            } => paint_border(*bounds, *radii, *widths, *color, *dashed, origin, window),
            Shape::StyledBorder {
                bounds,
                radii,
                widths,
                colors,
                styles,
            } => {
                let border = StyledBorderSpec {
                    bounds: *bounds,
                    radii: *radii,
                    widths: *widths,
                    colors: *colors,
                    styles: *styles,
                };
                self.paint_styled_border(border, list, origin, window);
            }
            Shape::Shadow {
                bounds,
                radii,
                offset,
                blur,
                spread,
                color,
                inset,
                cutout,
            } => {
                let shadow = ShadowSpec {
                    bounds: *bounds,
                    radii: *radii,
                    offset: *offset,
                    blur: *blur,
                    spread: *spread,
                    color: *color,
                };
                self.paint_shadow_cmd(shadow, (*inset, *cutout), list, origin, window);
            }
            _ => {}
        }
    }

    fn paint_styled_border(
        &self,
        border: StyledBorderSpec,
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) {
        let scale = window.scale_factor();
        let baked = self
            .state
            .borrow_mut()
            .pictures
            .styled_border(list, border, scale);
        if let Some(baked) = baked {
            paint_baked(baked, scale, origin, window);
        }
    }

    fn paint_elliptical_fill(
        &self,
        bounds: Rect,
        (radii_x, radii_y): ([f32; 4], [f32; 4]),
        paint: &crate::plan::Paint,
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) {
        if radii_x == radii_y {
            self.fill(bounds, radii_x, paint, list, origin, window);
            return;
        }
        let scale = window.scale_factor();
        let baked = self.state.borrow_mut().pictures.elliptical_fill(
            list,
            (bounds, radii_x, radii_y, paint),
            scale,
        );
        if let Some(baked) = baked {
            paint_baked(baked, scale, origin, window);
        } else {
            let radii = [0, 1, 2, 3].map(|i| (radii_x[i] + radii_y[i]) * 0.5);
            self.fill(bounds, radii, paint, list, origin, window);
        }
    }

    fn paint_baked_border_image(
        &self,
        spec: BorderImageSpec<'_>,
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) {
        let scale = window.scale_factor();
        let baked = self
            .state
            .borrow_mut()
            .pictures
            .border_image(list, spec, scale);
        if let Some(baked) = baked {
            paint_baked(baked, scale, origin, window);
        } else {
            self.paint_border_image(spec, list, origin, window);
        }
    }

    fn paint_shadow_cmd(
        &self,
        shadow: ShadowSpec,
        (inset, cutout): (bool, bool),
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) {
        let ShadowSpec {
            bounds,
            radii,
            offset,
            blur,
            spread,
            color,
        } = shadow;
        if color[3] <= 0. {
            return;
        }
        if !inset && cutout {
            if radii == [0.; 4] {
                let strips = shadow_cutout_strips(bounds, offset, blur, spread);
                let at = in_window(origin, bounds);
                for strip in strips.into_iter().flatten() {
                    let mask = Some(ContentMask {
                        bounds: in_window(origin, strip),
                    });
                    window.with_content_mask(mask, |window| {
                        paint_shadow_shape(at, radii, (offset, blur, spread, color, false), window);
                    });
                }
                return;
            }
            let scale = window.scale_factor();
            let view = window.viewport_size();
            let viewport = Rect::new(
                -f32::from(origin.x),
                -f32::from(origin.y),
                f32::from(view.width),
                f32::from(view.height),
            );
            let baked = self
                .state
                .borrow_mut()
                .pictures
                .shadow_cutout(list, shadow, viewport, scale);
            if let Some(baked) = baked {
                paint_baked(baked, scale, origin, window);
                return;
            }
        }
        paint_shadow_shape(
            in_window(origin, bounds),
            radii,
            (offset, blur, spread, color, inset),
            window,
        );
    }

    fn paint_border_image(
        &self,
        spec: BorderImageSpec<'_>,
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) {
        let BorderImageSpec {
            bounds,
            widths,
            paint,
            fill_center,
            ..
        } = spec;
        if fill_center {
            self.fill(bounds, [0.; 4], paint, list, origin, window);
            return;
        }
        let [top, right, bottom, left] = widths;
        let (x, y, w, h) = (bounds.x, bounds.y, bounds.width, bounds.height);
        for strip in [
            Rect::new(x, y, w, top),
            Rect::new(x + w - right, y + top, right, (h - top - bottom).max(0.)),
            Rect::new(x, y + h - bottom, w, bottom),
            Rect::new(x, y + top, left, (h - top - bottom).max(0.)),
        ] {
            if strip.width > 0. && strip.height > 0. {
                self.fill(strip, [0.; 4], paint, list, origin, window);
            }
        }
    }

    /// Replays `commands` in order, offloading CSS effect scopes to cached software bakes.
    fn paint_commands(
        &self,
        commands: &[Command],
        ctx: PaintCtx<'_>,
        window: &mut Window,
        cx: &App,
    ) {
        let mut at = 0;
        while at < commands.len() {
            match &commands[at].shape {
                Shape::MaskBegin(mask) => {
                    let len = masked::group_len(&commands[at..]);
                    let group = &commands[at + 1..at + len];
                    self.paint_masked(mask, group, ctx, window, cx);
                    at += len + 1;
                }
                Shape::FilterBegin { bounds, filters } => {
                    let len = screenshot::filter_group_len(&commands[at..]);
                    let group = &commands[at + 1..at + len];
                    self.paint_filtered(*bounds, filters, group, ctx, window, cx);
                    at += len + 1;
                }
                Shape::TransformBegin(matrix) => {
                    let len = masked::transform_group_len(&commands[at..]);
                    let group = &commands[at + 1..at + len];
                    self.paint_transformed(*matrix, group, ctx, window, cx);
                    at += len + 1;
                }
                Shape::BlendBegin(mode) => {
                    let len = masked::blend_group_len(&commands[at..]);
                    let group = &commands[at + 1..at + len];
                    self.paint_blended(&commands[..at], *mode, group, ctx, window, cx);
                    at += len + 1;
                }
                Shape::BackdropFilter {
                    bounds,
                    radii,
                    filters,
                } => {
                    self.paint_backdrop_filter(
                        &commands[..at],
                        (*bounds, *radii, filters, commands[at].clip),
                        ctx,
                        window,
                        cx,
                    );
                    at += 1;
                }
                Shape::TextClipBegin(plan) => {
                    let len = masked::text_clip_group_len(&commands[at..]);
                    let group = &commands[at + 1..at + len];
                    self.paint_text_clip(plan, group, ctx, window, cx);
                    at += len + 1;
                }
                Shape::RoundedClipBegin { bounds, radii } => {
                    let len = masked::rounded_clip_group_len(&commands[at..]);
                    let group = &commands[at + 1..at + len];
                    self.paint_rounded_clip(*bounds, *radii, group, ctx, window, cx);
                    at += len + 1;
                }
                Shape::OpacityBegin(alpha) => {
                    let len = masked::opacity_group_len(&commands[at..]);
                    let group = &commands[at + 1..at + len];
                    self.paint_opacity_group(*alpha, group, ctx, window, cx);
                    at += len + 1;
                }
                _ => at += self.paint_plain_step(commands, at, ctx.list, ctx.origin, window),
            }
        }
    }

    fn paint_plain_step(
        &self,
        commands: &[Command],
        at: usize,
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) -> usize {
        if at + 1 < commands.len()
            && self.try_paint_filled_border(&commands[at], &commands[at + 1], origin, window)
        {
            return 2;
        }
        self.paint_command(&commands[at], list, origin, window);
        1
    }

    /// Whether a rectangle of the page is in the window and in its clip.
    fn shows(
        &self,
        bounds: Rect,
        clip: Option<Rect>,
        origin: gpui::Point<Pixels>,
        window: &Window,
    ) -> bool {
        let at = in_window(origin, bounds);
        let view = Bounds::new(point(px(0.), px(0.)), window.viewport_size());
        at.intersects(&view) && clip.is_none_or(|clip| at.intersects(&in_window(origin, clip)))
    }

    /// Merges an opaque `Shape::Fill` immediately followed by a matching `Shape::Border` into a
    /// single GPUI `quad` so rounded corners get exact inner/outer antialiasing without halo bleed.
    fn try_paint_filled_border(
        &self,
        fill_cmd: &Command,
        border_cmd: &Command,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) -> bool {
        let (
            Shape::Fill {
                bounds: fb,
                radii: fr,
                paint,
            },
            Shape::Border {
                bounds: bb,
                radii: br,
                widths,
                color,
                dashed,
            },
        ) = (&fill_cmd.shape, &border_cmd.shape)
        else {
            return false;
        };
        if fill_cmd.clip != border_cmd.clip || fb != bb || fr != br || color[3] <= 0. {
            return false;
        }
        let Some(background) = opaque_quad_background(paint) else {
            return false;
        };
        if !self.shows(*fb, fill_cmd.clip, origin, window) {
            return true;
        }
        let mask = fill_cmd.clip.map(|clip| ContentMask {
            bounds: in_window(origin, clip),
        });
        window.with_content_mask(mask, |window| {
            window.paint_quad(gpui::quad(
                in_window(origin, *fb),
                corners(*fr),
                background,
                border_edges(*widths),
                hsla(*color),
                border_style(*dashed),
            ));
        });
        true
    }

    fn fill(
        &self,
        bounds: Rect,
        radii: [f32; 4],
        paint: &Paint,
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) {
        let at = in_window(origin, bounds);
        let background: Background = match paint {
            Paint::Solid(color) => hsla(*color).into(),
            Paint::Linear { angle, from, to } => linear_gradient(
                *angle,
                linear_color_stop(hsla(from.0), from.1),
                linear_color_stop(hsla(to.0), to.1),
            ),
            Paint::Raster { key, alpha } => {
                if let Some(picture) = self.picture(*key, *alpha, list, window) {
                    // An error is a picture GPUI could not take; the box stays as it is.
                    let _ = window.paint_image(at, at, corners(radii), picture, 0, false);
                }
                return;
            }
        };
        let mut quad = gpui::fill(at, background);
        quad.corner_radii = corners(radii);
        window.paint_quad(quad);
    }

    /// A picture the page loaded, the whole of it over `bounds`, of which `visible` shows.
    fn page_picture(
        &self,
        bounds: Rect,
        visible: Rect,
        radii: [f32; 4],
        (key, frame, alpha, vectors): (ImageKey, usize, f32, &[VectorSpec]),
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) {
        // An SVG is drawn at the size it is shown at, in the window pixels.
        let scale = window.scale_factor();
        let pixels = [bounds.width * scale, bounds.height * scale];
        let Some(picture) = self
            .state
            .borrow_mut()
            .pictures
            .page(key, frame, alpha, vectors, pixels)
        else {
            return;
        };
        let t0 = crate::img_diag::enabled().then(Instant::now);
        // An error is a picture GPUI could not take; the page shows without it.
        let _ = window.paint_image(
            in_window(origin, visible),
            in_window(origin, bounds),
            corners(radii),
            picture,
            0,
            false,
        );
        if let Some(t) = t0 {
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            crate::img_diag::with_mut(|d| {
                d.img_draw_n += 1;
                d.gpui_paint_img_ms += ms;
            });
        }
    }

    /// A live video frame from [`Pictures::video`], stretched over `bounds` and clipped to `visible`.
    fn video_picture(
        &self,
        bounds: Rect,
        visible: Rect,
        radii: [f32; 4],
        (node, alpha): (NodeId, f32),
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) {
        let scale = window.scale_factor().max(1.0);
        let phys_w = (bounds.width * scale).ceil().max(0.0) as u32;
        let phys_h = (bounds.height * scale).ceil().max(0.0) as u32;
        let picture = {
            let mut state = self.state.borrow_mut();
            if let Some(sink) = &state.live_videos
                && phys_w > 0
                && phys_h > 0
            {
                sink.set_display_size(node, phys_w, phys_h);
            }
            state.pictures.video(node, alpha)
        };
        let Some(picture) = picture else {
            return;
        };
        let _ = window.paint_image(
            in_window(origin, visible),
            in_window(origin, bounds),
            corners(radii),
            picture,
            0,
            false,
        );
    }

    /// The picture of a gradient the renderer asked the shell to rasterise, for the window's scale
    /// and the opacity it is shown with.
    fn picture(
        &self,
        key: ImageKey,
        alpha: f32,
        list: &DisplayList,
        window: &Window,
    ) -> Option<Arc<RenderImage>> {
        let spec = list.rasters.iter().find(|spec| spec.key == key)?;
        let scale = window.scale_factor().ceil().max(1.);
        self.state.borrow_mut().pictures.get(spec, scale, alpha)
    }
}

/// Returns the visible rectangle to cull a shape against the viewport, or `None` to skip culling.
fn shape_seen(shape: &Shape) -> Option<Option<Rect>> {
    match shape {
        Shape::Glyphs { bounds, .. }
        | Shape::Fill { bounds, .. }
        | Shape::EllipticalFill { bounds, .. }
        | Shape::BorderImage { bounds, .. }
        | Shape::Border { bounds, .. }
        | Shape::StyledBorder { bounds, .. } => Some(Some(*bounds)),
        Shape::Picture {
            bounds, visible, ..
        }
        | Shape::Video {
            bounds, visible, ..
        } => Some(visible.intersection(bounds)),
        _ => None,
    }
}

/// Splits the outer shadow reach outside a square-cornered box `bounds` into at most 4
/// pairwise-disjoint strips (top, bottom, left, right) so GPUI can render cutout drop shadows
/// directly on the GPU with zero CPU pixmap baking or blur.
pub(super) fn shadow_cutout_strips(
    bounds: Rect,
    offset: [f32; 2],
    blur: f32,
    spread: f32,
) -> [Option<Rect>; 4] {
    let reach = (blur.max(0.) * 1.5).ceil() + 2.;
    let sx0 = bounds.x + offset[0] - spread - reach;
    let sy0 = bounds.y + offset[1] - spread - reach;
    let sw = bounds.width + 2. * (spread + reach);
    let sh = bounds.height + 2. * (spread + reach);
    if sw <= 0. || sh <= 0. {
        return [None; 4];
    }
    let sx1 = sx0 + sw;
    let sy1 = sy0 + sh;
    let bx0 = bounds.x;
    let by0 = bounds.y;
    let bx1 = bounds.x + bounds.width;
    let by1 = bounds.y + bounds.height;
    let strip = |x0: f32, y0: f32, x1: f32, y1: f32| {
        let (w, h) = (x1 - x0, y1 - y0);
        (w > 0. && h > 0.).then_some(Rect::new(x0, y0, w, h))
    };
    let top = strip(sx0, sy0, sx1, sy1.min(by0));
    let bottom = strip(sx0, sy0.max(by1), sx1, sy1);
    let mid_y0 = sy0.max(by0);
    let mid_y1 = sy1.min(by1);
    let left = strip(sx0, mid_y0, sx1.min(bx0), mid_y1);
    let right = strip(sx0.max(bx1), mid_y0, sx1, mid_y1);
    [top, bottom, left, right]
}

/// Draws one box shadow, inside the box or behind it.
///
/// CSS Backgrounds 3 §7.1.2 defines `blur-radius` as `2 * sigma`, whereas GPUI's shadow shader
/// integrates with `blur_radius` directly as Gaussian standard deviation `sigma`.
fn paint_shadow_shape(
    at: Bounds<Pixels>,
    radii: [f32; 4],
    (offset, blur, spread, color, inset): ([f32; 2], f32, f32, Rgba, bool),
    window: &mut Window,
) {
    if color[3] <= 0. {
        return;
    }
    let sigma = blur.max(0.) * 0.5;
    let shadow = gpui::BoxShadow {
        color: hsla(color),
        offset: point(px(offset[0]), px(offset[1])),
        blur_radius: px(sigma),
        spread_radius: px(spread),
        inset,
    };
    if shadow.inset {
        window.paint_inset_shadows(at, corners(radii), &[shadow]);
    } else {
        let shadow_w = f32::from(at.size.width) + 2. * spread;
        let shadow_h = f32::from(at.size.height) + 2. * spread;
        if shadow_w <= 0. || shadow_h <= 0. {
            return;
        }
        let shadow_radii = screenshot::outer_shadow_radii(radii, spread, [shadow_w, shadow_h]);
        window.paint_drop_shadows(at, corners(shadow_radii), &[shadow]);
    }
}

/// Draws an underline, an overline (`through` false) or a line through text.
fn paint_decoration(
    bounds: Rect,
    color: Rgba,
    style: DecorationStyle,
    through: bool,
    origin: gpui::Point<Pixels>,
    window: &mut Window,
) {
    let color = hsla(color);
    match style {
        DecorationStyle::Double => {
            let gap = (bounds.height * 1.5).max(1.5);
            let top = Rect::new(bounds.x, bounds.y - gap * 0.5, bounds.width, bounds.height);
            let bot = Rect::new(bounds.x, bounds.y + gap * 0.5, bounds.width, bounds.height);
            window.paint_quad(gpui::fill(in_window(origin, top), color));
            window.paint_quad(gpui::fill(in_window(origin, bot), color));
        }
        DecorationStyle::Dashed | DecorationStyle::Dotted => {
            let thick = bounds.height.max(1.);
            let (dash, gap) = if style == DecorationStyle::Dotted {
                (thick, thick)
            } else {
                (thick * 3., thick * 2.)
            };
            let mut x = bounds.x;
            let end = bounds.x + bounds.width;
            while x < end {
                let w = dash.min(end - x);
                let seg = Rect::new(x, bounds.y, w, bounds.height);
                window.paint_quad(gpui::fill(in_window(origin, seg), color));
                x += dash + gap;
            }
        }
        DecorationStyle::Solid | DecorationStyle::Wavy => {
            let at = in_window(origin, bounds);
            if through && style == DecorationStyle::Solid {
                let st = StrikethroughStyle {
                    thickness: px(bounds.height),
                    color: Some(color),
                };
                window.paint_strikethrough(at.origin, at.size.width, &st);
            } else {
                let ul = UnderlineStyle {
                    thickness: px(bounds.height),
                    color: Some(color),
                    wavy: style == DecorationStyle::Wavy,
                };
                window.paint_underline(at.origin, at.size.width, &ul);
            }
        }
    }
}

fn border_edges(widths: [f32; 4]) -> Edges<Pixels> {
    Edges {
        top: px(widths[0]),
        right: px(widths[1]),
        bottom: px(widths[2]),
        left: px(widths[3]),
    }
}

fn border_style(dashed: bool) -> BorderStyle {
    if dashed {
        BorderStyle::Dashed
    } else {
        BorderStyle::Solid
    }
}

fn opaque_quad_background(paint: &Paint) -> Option<Background> {
    match paint {
        Paint::Solid(c) if c[3] >= 0.999 => Some(hsla(*c).into()),
        Paint::Linear { angle, from, to } if from.0[3] >= 0.999 && to.0[3] >= 0.999 => {
            Some(linear_gradient(
                *angle,
                linear_color_stop(hsla(from.0), from.1),
                linear_color_stop(hsla(to.0), to.1),
            ))
        }
        _ => None,
    }
}

/// Returns the transparent backdrop color matching `border` so GPUI's straight-RGBA inner-border
/// `lerp(background, border, t)` interpolates alpha without darkening RGB toward black.
fn transparent_matching(border: Hsla) -> Hsla {
    Hsla { a: 0., ..border }
}

/// Draws a border: one colour, each side as wide as `widths` (top, right, bottom, left) says.
fn paint_border(
    bounds: Rect,
    radii: [f32; 4],
    widths: [f32; 4],
    color: Rgba,
    dashed: bool,
    origin: gpui::Point<Pixels>,
    window: &mut Window,
) {
    if color[3] <= 0. {
        return;
    }
    let border = hsla(color);
    window.paint_quad(gpui::quad(
        in_window(origin, bounds),
        corners(radii),
        transparent_matching(border),
        border_edges(widths),
        border,
        border_style(dashed),
    ));
}

/// Draws shaped glyphs from the left end of their baseline: each in the font that shaped it, an
/// emoji in colour. GPUI's `paint_emoji` takes no colour and does not follow the element's
/// opacity (`with_element_opacity` is `pub(crate)` in the fork), so an emoji whose faded alpha
/// is nothing is left out and one that is partly faded is drawn in full: the fork patch that makes
/// `with_element_opacity` public lifts that.
fn paint_glyphs(
    at: [f32; 2],
    size: f32,
    color: Rgba,
    glyphs: &verve_layout::Glyphs,
    orientation: verve_layout::GlyphOrientation,
    origin: gpui::Point<Pixels>,
    window: &mut Window,
) {
    let color = hsla(color);
    for glyph in glyphs.iter() {
        if glyph.is_emoji && color.a <= 0.004 {
            continue;
        }
        let place = match orientation {
            verve_layout::GlyphOrientation::Horizontal => {
                point(origin.x + px(at[0] + glyph.x), origin.y + px(at[1]))
            }
            verve_layout::GlyphOrientation::VerticalUpright
            | verve_layout::GlyphOrientation::VerticalSideways => point(
                origin.x + px(at[0] - size * 0.5),
                origin.y + px(at[1] + glyph.x + size * 0.85),
            ),
            verve_layout::GlyphOrientation::SidewaysLr => point(
                origin.x + px(at[0] - size * 0.5),
                origin.y + px(at[1] - glyph.x - size * 0.15),
            ),
        };
        let font = GpuiMeasurer::font_id(glyph.font);
        // An error is a glyph the platform could not draw; the text goes on without it.
        let _ = if glyph.is_emoji {
            window.paint_emoji(place, font, gpui::GlyphId(glyph.id), px(size))
        } else {
            window.paint_glyph(place, font, gpui::GlyphId(glyph.id), px(size), color)
        };
    }
}

fn in_window(origin: gpui::Point<Pixels>, rect: Rect) -> Bounds<Pixels> {
    Bounds::new(
        point(origin.x + px(rect.x), origin.y + px(rect.y)),
        size(px(rect.width), px(rect.height)),
    )
}

#[inline]
fn bounds_f32(b: Bounds<Pixels>) -> [f32; 4] {
    let x = f32::from(b.origin.x);
    let y = f32::from(b.origin.y);
    [
        x,
        y,
        x + f32::from(b.size.width),
        y + f32::from(b.size.height),
    ]
}

#[inline]
fn rects_overlap(a: [f32; 4], b: [f32; 4]) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

#[inline]
fn rect_union(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

/// Drops redundant `CursorStyle::Arrow` hitboxes that sit wholly over the base `Arrow` backdrop
/// without occluding any earlier non-`Arrow` cursor region.
#[derive(Default)]
pub(super) struct CursorHitboxFilter {
    union: Option<[f32; 4]>,
    rects: Vec<[f32; 4]>,
    overflow_union: Option<[f32; 4]>,
}

impl CursorHitboxFilter {
    const MAX_EXACT_RECTS: usize = 128;

    #[inline]
    pub(super) fn should_emit(&mut self, rect: [f32; 4], style: CursorStyle) -> bool {
        if style == CursorStyle::Arrow {
            return self.overlaps_non_arrow(rect);
        }
        self.record_non_arrow(rect);
        true
    }

    #[inline]
    fn overlaps_non_arrow(&self, rect: [f32; 4]) -> bool {
        let Some(u) = self.union else {
            return false;
        };
        if !rects_overlap(u, rect) {
            return false;
        }
        if let Some(ov) = self.overflow_union
            && rects_overlap(ov, rect)
        {
            return true;
        }
        self.rects.iter().any(|&r| rects_overlap(r, rect))
    }

    #[inline]
    fn record_non_arrow(&mut self, rect: [f32; 4]) {
        self.union = Some(match self.union {
            Some(u) => rect_union(u, rect),
            None => rect,
        });
        if self.rects.len() < Self::MAX_EXACT_RECTS {
            self.rects.push(rect);
        } else {
            self.overflow_union = Some(match self.overflow_union {
                Some(ov) => rect_union(ov, rect),
                None => rect,
            });
        }
    }
}

fn corners(radii: [f32; 4]) -> Corners<Pixels> {
    Corners {
        top_left: px(radii[0]),
        top_right: px(radii[1]),
        bottom_right: px(radii[2]),
        bottom_left: px(radii[3]),
    }
}

fn hsla([r, g, b, a]: Rgba) -> Hsla {
    gpui::Rgba { r, g, b, a }.into()
}

fn paint_baked(baked: Baked, scale: f32, origin: gpui::Point<Pixels>, window: &mut Window) {
    let at = in_window(
        origin,
        Rect::new(
            baked.x as f32 / scale,
            baked.y as f32 / scale,
            baked.image.size(0).width.0 as f32 / scale,
            baked.image.size(0).height.0 as f32 / scale,
        ),
    );
    // An error is a picture GPUI could not take; the group shows without it.
    let _ = window.paint_image(at, at, Corners::default(), baked.image, 0, false);
}

#[cfg(test)]
mod tests;
