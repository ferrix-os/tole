//! The scene: the tree turned into drawing operations, and the trait a
//! renderer plays them through (`docs/UI-FRAMEWORK.md` §4.6).
//!
//! A frame is made in two halves. [`Ui::scene`] walks the tree with the
//! properties settled, shapes the text and answers a list of [`DrawOp`]s
//! in logical pixels; [`play`] hands them to a [`Renderer`]. The CPU
//! renderer ([`crate::cpu`]) is tiny-skia; a GPU one later implements the
//! same trait.

use std::rc::Rc;

use compositor_text::Run;

use crate::item::{ItemId, Kind};
use crate::ui::Ui;
use crate::value::{Color, Elide, HAlign, VAlign};

/// A rectangle in logical pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    /// Left.
    pub x: f32,
    /// Top.
    pub y: f32,
    /// Width.
    pub w: f32,
    /// Height.
    pub h: f32,
}

impl Rect {
    /// A rectangle.
    #[must_use]
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Rect { x, y, w, h }
    }

    /// The right edge.
    #[must_use]
    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    /// The bottom edge.
    #[must_use]
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    /// Whether the point is inside.
    #[must_use]
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }

    /// The part both share; empty ones have no width or height.
    #[must_use]
    pub fn intersect(&self, other: &Rect) -> Rect {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        Rect::new(
            x,
            y,
            (self.right().min(other.right()) - x).max(0.0),
            (self.bottom().min(other.bottom()) - y).max(0.0),
        )
    }
}

/// One drawing operation.
#[derive(Clone, Debug, PartialEq)]
pub enum DrawOp {
    /// A rectangle filled, its corners rounded.
    Fill {
        /// Where.
        rect: Rect,
        /// The corners' radius.
        radius: f32,
        /// The colour.
        color: Color,
    },
    /// A rectangle's outline, `width` wide inside its edge.
    Stroke {
        /// Where.
        rect: Rect,
        /// The corners' radius.
        radius: f32,
        /// The line's width.
        width: f32,
        /// The colour.
        color: Color,
        /// Dashes and gaps this long each; 0 for a solid line.
        dash: f32,
    },
    /// A shaped run, its pen at (`x`, `baseline`) in buffer pixels, as
    /// the run is.
    Text {
        /// The glyphs.
        run: Rc<Run>,
        /// The text they show, its `…` included when it was cut.
        text: Rc<str>,
        /// The weight asked for.
        weight: u16,
        /// The pen's start.
        x: f32,
        /// The baseline.
        baseline: f32,
        /// The colour.
        color: Color,
    },
    /// A path filled and stroked; a transparent colour does nothing.
    Path {
        /// The path, in the window's logical pixels.
        path: Rc<crate::shape::Path>,
        /// What fills it.
        fill: Color,
        /// What strokes it.
        stroke: Color,
        /// The stroke's width.
        width: f32,
    },
    /// A picture, scaled into a rectangle.
    Image {
        /// Where.
        rect: Rect,
        /// The picture.
        image: crate::image::Image,
    },
    /// Cut what follows to a rectangle, inside any cut already made.
    PushClip(Rect),
    /// End the last cut.
    PopClip,
    /// Draw what follows together, then at this opacity.
    PushOpacity(f32),
    /// End the last group.
    PopOpacity,
}

/// What a scene is drawn through.
pub trait Renderer {
    /// A rectangle filled, its corners rounded by `radius`.
    fn fill(&mut self, rect: Rect, radius: f32, color: Color);
    /// A rectangle's outline, `width` wide inside its edge.
    fn stroke(&mut self, rect: Rect, radius: f32, width: f32, color: Color, dash: f32);
    /// A run, its pen at (`x`, `baseline`) in buffer pixels.
    fn text(&mut self, run: &Run, x: f32, baseline: f32, color: Color);
    /// A path filled with `fill` and stroked `width` wide with `stroke`.
    fn path(&mut self, path: &crate::shape::Path, fill: Color, stroke: Color, width: f32);
    /// `image` scaled into `rect`.
    fn image(&mut self, rect: Rect, image: &crate::image::Image);
    /// Cut what follows to `rect`.
    fn push_clip(&mut self, rect: Rect);
    /// End the last cut.
    fn pop_clip(&mut self);
    /// Draw what follows together, then at `opacity`.
    fn push_opacity(&mut self, opacity: f32);
    /// End the last group.
    fn pop_opacity(&mut self);
}

/// Hand `ops` to `renderer`.
pub fn play(ops: &[DrawOp], renderer: &mut dyn Renderer) {
    for op in ops {
        match op {
            DrawOp::Fill {
                rect,
                radius,
                color,
            } => renderer.fill(*rect, *radius, *color),
            DrawOp::Stroke {
                rect,
                radius,
                width,
                color,
                dash,
            } => renderer.stroke(*rect, *radius, *width, *color, *dash),
            DrawOp::Text {
                run,
                x,
                baseline,
                color,
                ..
            } => renderer.text(run, *x, *baseline, *color),
            DrawOp::Path {
                path,
                fill,
                stroke,
                width,
            } => renderer.path(path, *fill, *stroke, *width),
            DrawOp::Image { rect, image } => renderer.image(*rect, image),
            DrawOp::PushClip(rect) => renderer.push_clip(*rect),
            DrawOp::PopClip => renderer.pop_clip(),
            DrawOp::PushOpacity(opacity) => renderer.push_opacity(*opacity),
            DrawOp::PopOpacity => renderer.pop_opacity(),
        }
    }
}

impl Ui {
    /// The whole tree as drawing operations, roots in the order made.
    pub fn scene(&mut self) -> Vec<DrawOp> {
        self.scene_with_items().ops
    }

    /// The scene, and which of its operations each item drew.
    pub(crate) fn scene_with_items(&mut self) -> crate::damage::Scene {
        self.update();
        let mut scene = crate::damage::Scene::default();
        for root in self.roots.clone() {
            self.scene_of(root, (0.0, 0.0), &mut scene);
        }
        // The popups over it all, outside every cut; one may hold another.
        let mut at = 0;
        while let Some(&(popup, origin)) = scene.popups.get(at) {
            scene.overlay = Some(popup);
            let clips = core::mem::take(&mut scene.clips);
            self.scene_of(popup, origin, &mut scene);
            scene.clips = clips;
            at += 1;
        }
        scene.overlay = None;
        scene
    }

    /// `item` and its children, its parent's origin at `origin`.
    fn scene_of(&mut self, item: ItemId, origin: (f32, f32), scene: &mut crate::damage::Scene) {
        let Some(common) = self.common(item) else {
            return;
        };
        let opacity = self.get(common.opacity);
        if !self.get(common.visible) || opacity <= 0.0 {
            return;
        }
        if self.popup(item).is_some() && scene.overlay != Some(item) {
            scene.popups.push((item, origin));
            return;
        }
        let place = Rect::new(
            origin.0 + self.get(common.x),
            origin.1 + self.get(common.y),
            self.get(common.width),
            self.get(common.height),
        );
        let grouped = opacity < 1.0;
        scene.owners.push((scene.ops.len(), item));
        if grouped {
            scene.ops.push(DrawOp::PushOpacity(opacity));
            scene.opacity.push(opacity);
        }
        let start = scene.ops.len();
        scene.owners.push((start, item));
        let ops = &mut scene.ops;
        match self.kind(item) {
            Some(Kind::Rectangle(props)) => {
                let radius = self.get(props.radius);
                let color = self.get(props.color);
                if !color.is_transparent() {
                    ops.push(DrawOp::Fill {
                        rect: place,
                        radius,
                        color,
                    });
                }
                let width = self.get(props.border_width);
                let border = self.get(props.border_color);
                if width > 0.0 && !border.is_transparent() {
                    ops.push(DrawOp::Stroke {
                        rect: place,
                        radius,
                        width,
                        color: border,
                        dash: self.get(props.border_dash),
                    });
                }
            }
            Some(Kind::Text(props)) => self.text_op(props, place, ops),
            Some(Kind::TextInput(props)) => self.text_input_ops(item, props, place, ops),
            Some(Kind::Popup(props)) => {
                if self.get(props.modal) {
                    let window = self.window_rect();
                    ops.push(DrawOp::Fill {
                        rect: window,
                        radius: 0.0,
                        color: self.get(props.dim_color),
                    });
                }
            }
            Some(Kind::SplitView(props)) => self.split_ops(item, props, place, ops),
            Some(Kind::Canvas(props)) => self.canvas_ops(props, place, ops),
            Some(Kind::Image(props)) => self.image_ops(props, place, ops),
            Some(Kind::Shape(props)) => self.shape_ops(props, place, ops),
            _ => {}
        }
        let scale = self.scale();
        scene.record(item, start, scale);
        let clipped = self.get(common.clip);
        if clipped {
            scene.ops.push(DrawOp::PushClip(place));
            scene.push_clip(place);
        }
        for child in self.children(item).to_vec() {
            self.scene_of(child, (place.x, place.y), scene);
        }
        if clipped {
            scene.ops.push(DrawOp::PopClip);
            let _ = scene.clips.pop();
        }
        if grouped {
            scene.ops.push(DrawOp::PopOpacity);
            let _ = scene.opacity.pop();
        }
    }

    /// A `Text`'s run, placed in `place` as the lode viewer places its
    /// labels: the pen and the baseline on whole buffer pixels.
    fn text_op(&mut self, props: crate::item::TextProps, place: Rect, ops: &mut Vec<DrawOp>) {
        let text = self.get(props.text);
        let color = self.get(props.color);
        if text.is_empty() || color.is_transparent() {
            return;
        }
        let font = self.get(props.font);
        let scale = self.scale();
        let (run, text) = match self.get(props.elide) {
            Elide::Right if place.w > 0.0 => {
                self.text.run_within(&font, scale, &text, place.w * scale)
            }
            _ => (self.text.run(&font, scale, &text), text),
        };
        let width = run.width / scale;
        let x = match self.get(props.horizontal_alignment) {
            HAlign::Left => place.x,
            HAlign::Center => place.x + (place.w - width) / 2.0,
            HAlign::Right => place.right() - width,
        };
        let (top, height) = (place.y * scale, place.h * scale);
        let baseline = match self.get(props.vertical_alignment) {
            VAlign::Top => top + run.ascent,
            VAlign::Center => top + (height - (run.ascent + run.descent)) / 2.0 + run.ascent,
            VAlign::Bottom => top + height - run.descent,
        };
        ops.push(DrawOp::Text {
            run,
            text,
            weight: font.weight,
            x: (x * scale).round(),
            baseline: baseline.round(),
            color,
        });
    }
}
