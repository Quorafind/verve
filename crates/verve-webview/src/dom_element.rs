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
    InspectorElementId, IntoElement, LayoutId, MouseDownEvent, MouseExitEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, RenderImage, ScrollWheelEvent, StrikethroughStyle, Style, UnderlineStyle,
    Window, linear_color_stop, linear_gradient, point, px, size, transparent_black,
};
use verve_dom::{NodeId, Rect};
use verve_layout::{
    BlendMode, DecorationStyle, DisplayList, FilterOp, ImageKey, Rgba, VectorSpec, trace,
};

use crate::cursor;
use crate::dom_view::DomState;
use crate::effects_bake;
use crate::ime;
use crate::input;
use crate::masked;
use crate::pictures::Baked;
use crate::plan::{Command, MaskPlan, Paint, Shape, TextClipPlan};
use crate::screenshot;
use crate::text_measurer::GpuiMeasurer;
use crate::wheel;

/// The page of a window, drawn from the state it shares with its view.
pub(crate) struct DomElement {
    state: Rc<RefCell<DomState>>,
}

impl DomElement {
    /// Registers what the frame listens to: the pointer, the wheel and, when a field has the
    /// keyboard, the platform's text input.
    fn listen(&self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let origin = bounds.origin;
        self.state.borrow_mut().input.origin = origin;
        let state = Rc::clone(&self.state);
        window.on_mouse_event(move |event: &gpui::FileDropEvent, phase, window, _| {
            if phase.bubble() && matches!(event, gpui::FileDropEvent::Exited) {
                crate::drop::left(&mut state.borrow_mut());
                window.refresh();
            }
        });
        let state = Rc::clone(&self.state);
        window.on_mouse_event(move |event: &ScrollWheelEvent, phase, window, _| {
            if phase.bubble() && bounds.contains(&event.position) {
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
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
            if phase.bubble() {
                input::mouse_up(&state, event, origin, cx);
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
        Self { state }
    }
}

impl IntoElement for DomElement {
    type Element = Self;

    fn into_element(self) -> Self {
        self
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
        // A wheel that is easing moves the prediction a frame at a time.
        if state.step_glides(std::time::Instant::now()) {
            window.request_animation_frame();
        }
        let Some(plan) = state.plan() else {
            return Vec::new();
        };
        // Every hitbox of the page is one of the frame, so the topmost box under the pointer says
        // the cursor; an `auto` one is worked out from the page (a link is a hand).
        // A run of text goes in where it was painted, so a box painted after it covers it.
        let mut texts = plan.texts.iter().peekable();
        let mut stack = Vec::new();
        for (index, hitbox) in plan.hitboxes.iter().enumerate() {
            while let Some(text) = texts.next_if(|text| text.after <= index) {
                if let Some((_, shown)) = state.text_cursor(text.node) {
                    let at = in_window(bounds.origin, text.bounds).intersect(&bounds);
                    if !at.is_empty() {
                        stack.push((window.insert_hitbox(at, HitboxBehavior::Normal), shown));
                    }
                }
            }
            let at = in_window(bounds.origin, hitbox.bounds).intersect(&bounds);
            if !at.is_empty() {
                let shown = state.cursor_of(hitbox.node, hitbox.cursor);
                stack.push((window.insert_hitbox(at, HitboxBehavior::Normal), shown));
            }
        }
        for text in texts {
            if let Some((_, shown)) = state.text_cursor(text.node) {
                let at = in_window(bounds.origin, text.bounds).intersect(&bounds);
                if !at.is_empty() {
                    stack.push((window.insert_hitbox(at, HitboxBehavior::Normal), shown));
                }
            }
        }
        stack
            .into_iter()
            .map(|(hitbox, shown)| (hitbox, cursor::style(shown)))
            .collect()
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
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                self.paint_commands(&plan.commands, &list, bounds.origin, viewport, window, cx);
            });
            self.state.borrow_mut().pictures.end_frame();
            self.blink(&plan, window, cx);
        }
        self.listen(bounds, window, cx);
        drop(span);
        self.note_frame();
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
        for picture in retired {
            // An error is a picture GPUI never had.
            let _ = window.drop_image(picture);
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
                ..
            } => paint_glyphs(*at, *size, *color, glyphs, origin, window),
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
            } => {
                self.paint_elliptical_fill(*bounds, *radii_x, *radii_y, paint, list, origin, window)
            }
            Shape::BorderImage {
                bounds,
                widths,
                paint,
                slice,
                fill_center,
            } => self.paint_baked_border_image(
                *bounds,
                *widths,
                paint,
                *slice,
                *fill_center,
                list,
                origin,
                window,
            ),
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
                let scale = window.scale_factor();
                let baked = self
                    .state
                    .borrow_mut()
                    .pictures
                    .styled_border(list, *bounds, *radii, *widths, *colors, *styles, scale);
                if let Some(baked) = baked {
                    paint_baked(baked, scale, origin, window);
                }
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
            } => self.paint_shadow_cmd(
                *bounds,
                *radii,
                (*offset, *blur, *spread, *color, *inset, *cutout),
                list,
                origin,
                window,
            ),
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_elliptical_fill(
        &self,
        bounds: Rect,
        radii_x: [f32; 4],
        radii_y: [f32; 4],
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

    #[allow(clippy::too_many_arguments)]
    fn paint_baked_border_image(
        &self,
        bounds: Rect,
        widths: [f32; 4],
        paint: &crate::plan::Paint,
        slice: [f32; 4],
        fill_center: bool,
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) {
        let scale = window.scale_factor();
        let baked = self.state.borrow_mut().pictures.border_image(
            list,
            bounds,
            widths,
            paint,
            slice,
            fill_center,
            scale,
        );
        if let Some(baked) = baked {
            paint_baked(baked, scale, origin, window);
        } else {
            self.paint_border_image(bounds, widths, paint, fill_center, list, origin, window);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_shadow_cmd(
        &self,
        bounds: Rect,
        radii: [f32; 4],
        spec: ([f32; 2], f32, f32, [f32; 4], bool, bool),
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) {
        let (offset, blur, spread, color, inset, cutout) = spec;
        if !inset && cutout {
            let scale = window.scale_factor();
            let view = window.viewport_size();
            let viewport = Rect::new(
                -f32::from(origin.x),
                -f32::from(origin.y),
                f32::from(view.width),
                f32::from(view.height),
            );
            let baked = self.state.borrow_mut().pictures.shadow_cutout(
                list,
                bounds,
                radii,
                (offset, blur, spread, color),
                viewport,
                scale,
            );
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

    #[allow(clippy::too_many_arguments)]
    fn paint_border_image(
        &self,
        bounds: Rect,
        widths: [f32; 4],
        paint: &crate::plan::Paint,
        fill_center: bool,
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) {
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
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        viewport: Rect,
        window: &mut Window,
        cx: &App,
    ) {
        let mut at = 0;
        while at < commands.len() {
            match &commands[at].shape {
                Shape::MaskBegin(mask) => {
                    let len = masked::group_len(&commands[at..]);
                    let group = &commands[at + 1..at + len];
                    self.paint_masked(mask, group, list, origin, window, cx);
                    at += len + 1;
                }
                Shape::FilterBegin { bounds, filters } => {
                    let len = screenshot::filter_group_len(&commands[at..]);
                    let group = &commands[at + 1..at + len];
                    self.paint_filtered(
                        *bounds, filters, group, list, origin, viewport, window, cx,
                    );
                    at += len + 1;
                }
                Shape::TransformBegin(matrix) => {
                    let len = masked::transform_group_len(&commands[at..]);
                    let group = &commands[at + 1..at + len];
                    self.paint_transformed(*matrix, group, list, origin, viewport, window, cx);
                    at += len + 1;
                }
                Shape::BlendBegin(mode) => {
                    let len = masked::blend_group_len(&commands[at..]);
                    let group = &commands[at + 1..at + len];
                    self.paint_blended(
                        &commands[..at],
                        *mode,
                        group,
                        list,
                        origin,
                        viewport,
                        window,
                        cx,
                    );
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
                        list,
                        origin,
                        viewport,
                        window,
                        cx,
                    );
                    at += 1;
                }
                Shape::TextClipBegin(plan) => {
                    let len = masked::text_clip_group_len(&commands[at..]);
                    let group = &commands[at + 1..at + len];
                    self.paint_text_clip(plan, group, list, origin, window, cx);
                    at += len + 1;
                }
                Shape::RoundedClipBegin { bounds, radii } => {
                    let len = masked::rounded_clip_group_len(&commands[at..]);
                    let group = &commands[at + 1..at + len];
                    self.paint_rounded_clip(
                        *bounds, *radii, group, list, origin, viewport, window, cx,
                    );
                    at += len + 1;
                }
                Shape::OpacityBegin(alpha) => {
                    let len = masked::opacity_group_len(&commands[at..]);
                    let group = &commands[at + 1..at + len];
                    self.paint_opacity_group(*alpha, group, list, origin, viewport, window, cx);
                    at += len + 1;
                }
                _ => {
                    self.paint_command(&commands[at], list, origin, window);
                    at += 1;
                }
            }
        }
    }

    /// A mask group: the picture the software painter made of it, and unmasked text fallback when
    /// software glyph rasterization is unavailable.
    fn paint_masked(
        &self,
        mask: &MaskPlan,
        group: &[Command],
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
        cx: &App,
    ) {
        let scale = window.scale_factor();
        let seen = masked::device_rect(mask.bounds, scale)
            .map(|(x, y, w, h)| Rect::new(x as f32, y as f32, w as f32, h as f32))
            .map(|r| Rect::new(r.x / scale, r.y / scale, r.width / scale, r.height / scale));
        let baked_glyphs = self.state.borrow_mut().pictures.glyphs_available();
        if seen.is_some_and(|seen| self.shows(seen, None, origin, window)) {
            let baked = self.state.borrow_mut().pictures.masked(
                list,
                (mask, group),
                scale,
                Some(cx.text_system()),
            );
            if let Some(baked) = baked {
                paint_baked(baked, scale, origin, window);
            }
        }
        if !baked_glyphs {
            for command in group {
                if matches!(command.shape, Shape::Glyphs { .. }) {
                    self.paint_command(command, list, origin, window);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_filtered(
        &self,
        bounds: Rect,
        filters: &[FilterOp],
        group: &[Command],
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        viewport: Rect,
        window: &mut Window,
        cx: &App,
    ) {
        let margin = screenshot::filter_margin(filters);
        let seen = Rect::new(
            bounds.x - margin,
            bounds.y - margin,
            bounds.width + 2. * margin,
            bounds.height + 2. * margin,
        );
        if !self.shows(seen, None, origin, window) {
            return;
        }
        let scale = window.scale_factor();
        let baked = self.state.borrow_mut().pictures.filtered(
            list,
            (bounds, filters, group),
            viewport,
            scale,
            Some(cx.text_system()),
        );
        if let Some(baked) = baked {
            paint_baked(baked, scale, origin, window);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_transformed(
        &self,
        matrix: [f32; 6],
        group: &[Command],
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        viewport: Rect,
        window: &mut Window,
        cx: &App,
    ) {
        if let Some([tx, ty]) = effects_bake::pure_translation(matrix)
            && group.iter().all(|cmd| cmd.clip.is_none())
        {
            let shifted_origin = point(origin.x + px(tx), origin.y + px(ty));
            let shifted_view = Rect::new(
                viewport.x - tx,
                viewport.y - ty,
                viewport.width,
                viewport.height,
            );
            self.paint_commands(group, list, shifted_origin, shifted_view, window, cx);
            return;
        }
        if self.try_paint_scaled_pictures(matrix, group, list, origin, window) {
            return;
        }
        let Some(raw) = effects_bake::commands_bounds(group) else {
            return;
        };
        let transformed = effects_bake::transform_rect(raw, matrix);
        if !self.shows(transformed, None, origin, window) {
            return;
        }
        let scale = window.scale_factor();
        let baked = self.state.borrow_mut().pictures.transformed(
            list,
            (matrix, group),
            viewport,
            scale,
            Some(cx.text_system()),
        );
        if let Some(baked) = baked {
            paint_baked(baked, scale, origin, window);
        }
    }

    /// Fast GPU path for axis-aligned positive scale + translate over plain pictures (e.g.
    /// zoomed SVG maps and images): avoids CPU offscreen software baking on every zoom frame
    /// while keeping the underlying vector rasterization size stable.
    fn try_paint_scaled_pictures(
        &self,
        matrix: [f32; 6],
        group: &[Command],
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
    ) -> bool {
        if matrix[1].abs() >= 1e-4
            || matrix[2].abs() >= 1e-4
            || matrix[0] <= 0.
            || matrix[3] <= 0.
            || group.is_empty()
            || !group
                .iter()
                .all(|cmd| matches!(cmd.shape, Shape::Picture { .. }))
        {
            return false;
        }
        let [sx, _, _, sy, tx, ty] = matrix;
        let map = |r: Rect| Rect::new(r.x * sx + tx, r.y * sy + ty, r.width * sx, r.height * sy);
        let scale = window.scale_factor();
        for cmd in group {
            if let Shape::Picture {
                bounds,
                visible,
                radii,
                image,
                frame,
                alpha,
            } = &cmd.shape
            {
                let (dst_bounds, dst_visible) = (map(*bounds), map(*visible));
                if !self.shows(dst_visible, cmd.clip, origin, window) {
                    continue;
                }
                let raster_pixels = [bounds.width * scale, bounds.height * scale];
                let Some(picture) = self.state.borrow_mut().pictures.page(
                    *image,
                    *alpha,
                    &list.vectors,
                    raster_pixels,
                ) else {
                    continue;
                };
                let frame_idx = (*frame as usize).min(picture.frame_count().saturating_sub(1));
                let scaled_radii = radii.map(|r| r * sx.min(sy));
                let mask = cmd.clip.map(|clip| ContentMask {
                    bounds: in_window(origin, clip),
                });
                window.with_content_mask(mask, |window| {
                    let _ = window.paint_image(
                        in_window(origin, dst_visible),
                        in_window(origin, dst_bounds),
                        corners(scaled_radii),
                        picture,
                        frame_idx,
                        false,
                    );
                });
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_blended(
        &self,
        prior: &[Command],
        mode: BlendMode,
        group: &[Command],
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        viewport: Rect,
        window: &mut Window,
        cx: &App,
    ) {
        let Some(bounds) = effects_bake::commands_bounds(group) else {
            return;
        };
        if !self.shows(bounds, None, origin, window) {
            return;
        }
        let under = effects_bake::backdrop_slice(prior, bounds);
        let scale = window.scale_factor();
        let baked = self.state.borrow_mut().pictures.blended(
            list,
            (&under, mode, group),
            viewport,
            scale,
            Some(cx.text_system()),
        );
        if let Some(baked) = baked {
            paint_baked(baked, scale, origin, window);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_backdrop_filter(
        &self,
        prior: &[Command],
        (bounds, radii, filters, clip): (Rect, [f32; 4], &[FilterOp], Option<Rect>),
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        viewport: Rect,
        window: &mut Window,
        cx: &App,
    ) {
        if !self.shows(bounds, clip, origin, window) {
            return;
        }
        let margin = screenshot::filter_margin(filters);
        let sample = Rect::new(
            bounds.x - margin,
            bounds.y - margin,
            bounds.width + 2. * margin,
            bounds.height + 2. * margin,
        );
        let under = effects_bake::backdrop_slice(prior, sample);
        let scale = window.scale_factor();
        let baked = self.state.borrow_mut().pictures.backdrop_filtered(
            list,
            (&under, bounds, radii, filters),
            viewport,
            scale,
            Some(cx.text_system()),
        );
        if let Some(baked) = baked {
            let mask = clip.map(|c| ContentMask {
                bounds: in_window(origin, c),
            });
            window.with_content_mask(mask, |window| {
                paint_baked(baked, scale, origin, window);
            });
        }
    }

    fn paint_text_clip(
        &self,
        plan: &Arc<TextClipPlan>,
        group: &[Command],
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
        cx: &App,
    ) {
        if !self.shows(plan.bounds, None, origin, window) {
            return;
        }
        let scale = window.scale_factor();
        let has_glyphs = self.state.borrow_mut().pictures.glyphs_available();
        if has_glyphs {
            let baked = self.state.borrow_mut().pictures.text_clipped(
                list,
                (plan, group),
                scale,
                Some(cx.text_system()),
            );
            if let Some(baked) = baked {
                paint_baked(baked, scale, origin, window);
                return;
            }
        }
        // Fallback when software glyph rasterization is unavailable: draw glyphs using the
        // primary fill color so transparent text remains visible.
        let fallback_color = primary_fill_color(&plan.fills);
        for cmd in group {
            if let Shape::Glyphs {
                origin: at,
                size,
                color,
                glyphs,
                ..
            } = &cmd.shape
            {
                let effective = if color[3] > 0.004 {
                    *color
                } else {
                    fallback_color.unwrap_or(*color)
                };
                let mask = cmd.clip.map(|clip| ContentMask {
                    bounds: in_window(origin, clip),
                });
                window.with_content_mask(mask, |window| {
                    paint_glyphs(*at, *size, effective, glyphs, origin, window);
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_rounded_clip(
        &self,
        bounds: Rect,
        radii: [f32; 4],
        group: &[Command],
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        viewport: Rect,
        window: &mut Window,
        cx: &App,
    ) {
        if !self.shows(bounds, None, origin, window) {
            return;
        }
        let scale = window.scale_factor();
        let has_glyphs = self.state.borrow_mut().pictures.glyphs_available();
        let baked = self.state.borrow_mut().pictures.rounded_clipped(
            list,
            (bounds, radii, group),
            viewport,
            scale,
            Some(cx.text_system()),
        );
        if let Some(baked) = baked {
            paint_baked(baked, scale, origin, window);
        }
        if !has_glyphs {
            let mask = Some(ContentMask {
                bounds: in_window(origin, bounds),
            });
            window.with_content_mask(mask, |window| {
                for command in group {
                    if matches!(command.shape, Shape::Glyphs { .. }) {
                        self.paint_command(command, list, origin, window);
                    }
                }
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_opacity_group(
        &self,
        alpha: f32,
        group: &[Command],
        list: &DisplayList,
        origin: gpui::Point<Pixels>,
        viewport: Rect,
        window: &mut Window,
        cx: &App,
    ) {
        let Some(bounds) = effects_bake::commands_bounds(group) else {
            return;
        };
        if !self.shows(bounds, None, origin, window) {
            return;
        }
        let scale = window.scale_factor();
        let has_glyphs = self.state.borrow_mut().pictures.glyphs_available();
        let baked = self.state.borrow_mut().pictures.opacity_group(
            list,
            (alpha, group),
            viewport,
            scale,
            Some(cx.text_system()),
        );
        if let Some(baked) = baked {
            paint_baked(baked, scale, origin, window);
        }
        if !has_glyphs {
            for command in group {
                if let Shape::Glyphs {
                    origin: at,
                    size,
                    color,
                    glyphs,
                    ..
                } = &command.shape
                {
                    let faded = [color[0], color[1], color[2], color[3] * alpha];
                    let mask = command.clip.map(|clip| ContentMask {
                        bounds: in_window(origin, clip),
                    });
                    window.with_content_mask(mask, |window| {
                        paint_glyphs(*at, *size, faded, glyphs, origin, window);
                    });
                }
            }
        }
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
            .page(key, alpha, vectors, pixels)
        else {
            return;
        };
        let frame = frame.min(picture.frame_count().saturating_sub(1));
        // An error is a picture GPUI could not take; the page shows without it.
        let _ = window.paint_image(
            in_window(origin, visible),
            in_window(origin, bounds),
            corners(radii),
            picture,
            frame,
            false,
        );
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
        let Some(picture) = self.state.borrow_mut().pictures.video(node, alpha) else {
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

/// Draws one box shadow, inside the box or behind it.
fn paint_shadow_shape(
    at: Bounds<Pixels>,
    radii: [f32; 4],
    (offset, blur, spread, color, inset): ([f32; 2], f32, f32, Rgba, bool),
    window: &mut Window,
) {
    let shadow = gpui::BoxShadow {
        color: hsla(color),
        offset: point(px(offset[0]), px(offset[1])),
        blur_radius: px(blur),
        spread_radius: px(spread),
        inset,
    };
    if shadow.inset {
        window.paint_inset_shadows(at, corners(radii), &[shadow]);
    } else {
        window.paint_drop_shadows(at, corners(radii), &[shadow]);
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
    let edges = Edges {
        top: px(widths[0]),
        right: px(widths[1]),
        bottom: px(widths[2]),
        left: px(widths[3]),
    };
    let style = if dashed {
        BorderStyle::Dashed
    } else {
        BorderStyle::Solid
    };
    window.paint_quad(gpui::quad(
        in_window(origin, bounds),
        corners(radii),
        transparent_black(),
        edges,
        hsla(color),
        style,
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
    origin: gpui::Point<Pixels>,
    window: &mut Window,
) {
    let color = hsla(color);
    for glyph in glyphs.iter() {
        if glyph.is_emoji && color.a <= 0.004 {
            continue;
        }
        let place = point(origin.x + px(at[0] + glyph.x), origin.y + px(at[1]));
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

fn primary_fill_color(fills: &[Command]) -> Option<Rgba> {
    fills.iter().find_map(|cmd| match &cmd.shape {
        Shape::Fill { paint, .. } | Shape::EllipticalFill { paint, .. } => match paint {
            Paint::Solid(c) => Some(*c),
            Paint::Linear { from, .. } => Some(from.0),
            Paint::Raster { .. } => None,
        },
        _ => None,
    })
}
