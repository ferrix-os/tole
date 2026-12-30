//! A frame's drawing operations as a page's elements, and what changed
//! between two of them as the few steps that make one page the other.
//!
//! tole has laid everything out, so every element is placed where the
//! operation says and the browser lays nothing out. An element is known by
//! the item that drew it and which of its operations it is, so an item that
//! moves keeps its element, and a list that scrolls sends places alone.
//! Words are words: the text itself in the very font file it was shaped
//! with, each piece told how wide it was so that the page can hold it to
//! that.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::hash::{Hash as _, Hasher as _};

use compositor_text::Run;

use crate::item::ItemId;
use crate::render::{DrawOp, Rect};
use crate::shape::{LineCap, Path, PathCmd};
use crate::value::Color;

/// A number as CSS and SVG take it, to a hundredth.
struct N(f32);

impl std::fmt::Display for N {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let hundredths = (f64::from(self.0) * 100.0).round();
        if !hundredths.is_finite() {
            return f.write_str("0");
        }
        // Never `-0`.
        write!(f, "{}", (hundredths + 0.0) / 100.0)
    }
}

/// A colour as CSS takes it.
struct Css(Color);

impl std::fmt::Display for Css {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Color { r, g, b, a } = self.0;
        write!(f, "#{r:02x}{g:02x}{b:02x}{a:02x}")
    }
}

/// `text` as a JSON string, with nothing in it a page could take for
/// markup.
pub(crate) fn json(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '<' | '>' | '&' | '\u{2028}' | '\u{2029}' => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c if c < ' ' => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// What an element holds beside its style.
#[derive(Clone, Debug, PartialEq)]
enum Body {
    /// A box: a fill, an outline, a cut or a group.
    Box,
    /// Words: each piece's text, how far along it starts, how wide it is,
    /// and its face. The element's place is the baseline's start.
    Text(Vec<(String, f32, f32, usize)>),
    /// A drawing: an `svg`'s content.
    Drawing(String),
    /// A picture, by its name on the server.
    Image(u64),
}

/// An element.
#[derive(Clone, Debug)]
pub(crate) struct Node {
    /// Whose it is, and which of its operations.
    key: u64,
    /// Its number on the page.
    id: u32,
    /// Its place in its parent.
    at: (f32, f32),
    /// Its style but for the place.
    css: String,
    /// What it holds.
    body: Body,
    /// What it cuts or groups.
    children: Vec<Node>,
}

/// What the pages need beside the elements.
#[derive(Debug, Default)]
pub(crate) struct Used {
    /// The faces text was drawn with.
    pub(crate) faces: Vec<compositor_text::FaceId>,
    /// The pictures drawn, by name.
    pub(crate) images: Vec<(u64, crate::image::Image)>,
}

/// A path as an SVG's `d`, its corner at (`left`, `top`).
fn outline(path: &Path, left: f32, top: f32) -> String {
    let mut d = String::new();
    for cmd in path.cmds() {
        let p = |x: f32, y: f32| format!("{} {}", N(x - left), N(y - top));
        let _ = match *cmd {
            PathCmd::Move(x, y) => write!(d, "M{}", p(x, y)),
            PathCmd::Line(x, y) => write!(d, "L{}", p(x, y)),
            PathCmd::Quad(cx, cy, x, y) => write!(d, "Q{} {}", p(cx, cy), p(x, y)),
            PathCmd::Cubic(ax, ay, bx, by, x, y) => {
                write!(d, "C{} {} {}", p(ax, ay), p(bx, by), p(x, y))
            }
            PathCmd::Close => write!(d, "Z"),
            PathCmd::Circle(cx, cy, r) => write!(
                d,
                "M{}A{r} {r} 0 1 0 {}A{r} {r} 0 1 0 {}Z",
                p(cx - r, cy),
                p(cx + r, cy),
                p(cx - r, cy),
                r = N(r)
            ),
        };
    }
    d
}

/// `run`'s words: a piece for each stretch of one face, or the whole in one
/// where the glyphs do not follow the text (right to left).
fn pieces(run: &Run, text: &str, scale: f32) -> Vec<(String, f32, f32, usize)> {
    let Some(first) = run.glyphs.first() else {
        return Vec::new();
    };
    let forward = run
        .glyphs
        .windows(2)
        .all(|pair| matches!(pair, [a, b] if a.cluster <= b.cluster));
    if !forward {
        return vec![(text.to_owned(), 0.0, run.width / scale, first.face.index())];
    }
    let mut out: Vec<(String, f32, f32, usize)> = Vec::new();
    let mut glyphs = run.glyphs.iter().peekable();
    while let Some(glyph) = glyphs.next() {
        let next = glyphs.peek();
        let end = next.map_or(text.len(), |next| next.cluster);
        let piece = text.get(glyph.cluster..end).unwrap_or("");
        let face = glyph.face.index();
        let to = next.map_or(run.width, |next| next.x) / scale;
        match out.last_mut() {
            Some((words, x, w, of)) if *of == face => {
                words.push_str(piece);
                *w = to - *x;
            }
            _ => out.push((
                piece.to_owned(),
                glyph.x / scale,
                to - glyph.x / scale,
                face,
            )),
        }
    }
    out
}

/// Turns operations into elements.
struct Builder<'a> {
    /// The operations.
    ops: &'a [DrawOp],
    /// Whose they are, from each place on.
    owners: &'a [(usize, ItemId)],
    /// The buffer pixels to a logical one the text was shaped at.
    scale: f32,
    /// How many elements each item has so far.
    count: HashMap<ItemId, u32>,
    /// What they need.
    used: &'a mut Used,
}

impl Builder<'_> {
    /// The key of the operation at `at`.
    fn key(&mut self, at: usize) -> u64 {
        let after = self.owners.partition_point(|(from, _)| *from <= at);
        let owner = after.checked_sub(1).and_then(|i| self.owners.get(i));
        let mut hash = std::hash::DefaultHasher::new();
        if let Some((_, item)) = owner {
            let nth = self.count.entry(*item).or_default();
            *nth += 1;
            (item.parts(), *nth).hash(&mut hash);
        } else {
            (u32::MAX, at).hash(&mut hash);
        }
        hash.finish()
    }

    /// The elements from `at` on until the group they are in ends, their
    /// parent's corner at `origin`, and where that was.
    fn group(&mut self, mut at: usize, origin: (f32, f32)) -> (Vec<Node>, usize) {
        let mut out = Vec::new();
        while let Some(op) = self.ops.get(at) {
            let key = match op {
                DrawOp::PopClip | DrawOp::PopOpacity => return (out, at + 1),
                _ => self.key(at),
            };
            at += 1;
            let node = |at: (f32, f32), css: String, body: Body| Node {
                key,
                id: 0,
                at: (at.0 - origin.0, at.1 - origin.1),
                css,
                body,
                children: Vec::new(),
            };
            let corner = |rect: &Rect, radius: f32| {
                let radius = radius.min(rect.w / 2.0).min(rect.h / 2.0).max(0.0);
                let mut css = format!("width:{}px;height:{}px", N(rect.w), N(rect.h));
                if radius > 0.0 {
                    let _ = write!(css, ";border-radius:{}px", N(radius));
                }
                css
            };
            match op {
                DrawOp::Fill {
                    rect,
                    radius,
                    color,
                } => {
                    let css = format!("{};background:{}", corner(rect, *radius), Css(*color));
                    out.push(node((rect.x, rect.y), css, Body::Box));
                }
                DrawOp::Stroke {
                    rect,
                    radius,
                    width,
                    color,
                    dash,
                } if *dash <= 0.0 => {
                    let css = format!(
                        "{};box-shadow:inset 0 0 0 {}px {}",
                        corner(rect, *radius),
                        N(*width),
                        Css(*color)
                    );
                    out.push(node((rect.x, rect.y), css, Body::Box));
                }
                DrawOp::Stroke {
                    rect,
                    radius,
                    width,
                    color,
                    dash,
                } => {
                    let drawing = format!(
                        "<rect x=\"{0}\" y=\"{0}\" width=\"{1}\" height=\"{2}\" rx=\"{3}\" fill=\"none\" stroke=\"{4}\" stroke-width=\"{5}\" stroke-dasharray=\"{6}\"/>",
                        N(width / 2.0),
                        N((rect.w - width).max(0.0)),
                        N((rect.h - width).max(0.0)),
                        N((radius - width / 2.0).max(0.0)),
                        Css(*color),
                        N(*width),
                        N(*dash)
                    );
                    out.push(node(
                        (rect.x, rect.y),
                        String::new(),
                        Body::Drawing(drawing),
                    ));
                }
                DrawOp::Text {
                    run,
                    text,
                    weight,
                    x,
                    baseline,
                    color,
                } => {
                    for glyph in &run.glyphs {
                        if !self.used.faces.contains(&glyph.face) {
                            self.used.faces.push(glyph.face);
                        }
                    }
                    let css = format!(
                        "font-size:{}px;font-weight:{};color:{}",
                        N(run.px / self.scale),
                        weight,
                        Css(*color)
                    );
                    let words = Body::Text(pieces(run, text, self.scale));
                    out.push(node((x / self.scale, baseline / self.scale), css, words));
                }
                DrawOp::Path {
                    path,
                    fill,
                    stroke,
                    width,
                } => {
                    let Some(bounds) = path.bounds() else {
                        continue;
                    };
                    let mut drawing = format!(
                        "<path d=\"{}\" fill=\"{}\"",
                        outline(path, bounds.x, bounds.y),
                        Css(*fill)
                    );
                    if *width > 0.0 && !stroke.is_transparent() {
                        let style = path.style();
                        let cap = match style.cap {
                            LineCap::Butt => "butt",
                            LineCap::Round => "round",
                            LineCap::Square => "square",
                        };
                        let join = if style.miter { "miter" } else { "round" };
                        let _ = write!(
                            drawing,
                            " stroke=\"{}\" stroke-width=\"{}\" stroke-linecap=\"{cap}\" stroke-linejoin=\"{join}\"",
                            Css(*stroke),
                            N(*width)
                        );
                        if style.dash > 0.0 {
                            let _ = write!(drawing, " stroke-dasharray=\"{}\"", N(style.dash));
                        }
                    }
                    drawing.push_str("/>");
                    let place = (bounds.x, bounds.y);
                    out.push(node(place, String::new(), Body::Drawing(drawing)));
                }
                DrawOp::Image { rect, image } => {
                    let name = image.name();
                    if !self.used.images.iter().any(|(had, _)| *had == name) {
                        self.used.images.push((name, image.clone()));
                    }
                    out.push(node((rect.x, rect.y), corner(rect, 0.0), Body::Image(name)));
                }
                DrawOp::PushClip(rect) => {
                    let mut cut = node(
                        (rect.x, rect.y),
                        corner(rect, 0.0) + ";overflow:clip",
                        Body::Box,
                    );
                    (cut.children, at) = self.group(at, (rect.x, rect.y));
                    out.push(cut);
                }
                DrawOp::PushOpacity(opacity) => {
                    let mut group = node(origin, format!("opacity:{}", N(*opacity)), Body::Box);
                    (group.children, at) = self.group(at, origin);
                    out.push(group);
                }
                DrawOp::PopClip | DrawOp::PopOpacity => {}
            }
        }
        (out, at)
    }
}

/// The elements of a frame whose operations are `ops`, `owners` saying whose
/// each is, its text shaped at `scale`.
pub(crate) fn elements(
    ops: &[DrawOp],
    owners: &[(usize, ItemId)],
    scale: f32,
    used: &mut Used,
) -> Vec<Node> {
    let mut builder = Builder {
        ops,
        owners,
        scale: scale.max(f32::EPSILON),
        count: HashMap::new(),
        used,
    };
    builder.group(0, (0.0, 0.0)).0
}

/// A viewer's page: its elements as they are there.
#[derive(Debug, Default)]
pub(crate) struct Page {
    /// The elements, in paint order.
    nodes: Vec<Node>,
    /// The last number given.
    last: u32,
}

impl Page {
    /// Make the page `new`: the steps to it, as a JSON array's items, and
    /// nothing when it is so already.
    pub(crate) fn turn_into(&mut self, new: Vec<Node>) -> String {
        let mut steps = Steps {
            out: String::new(),
            last: self.last,
        };
        let old = std::mem::take(&mut self.nodes);
        self.nodes = steps.children(old, new, 0);
        self.last = steps.last;
        steps.out
    }
}

/// The steps being written.
struct Steps {
    /// So far.
    out: String,
    /// The last number given.
    last: u32,
}

impl Steps {
    /// Begin a step.
    fn step(&mut self, name: char, id: u32) {
        if !self.out.is_empty() {
            self.out.push(',');
        }
        let _ = write!(self.out, "[\"{name}\",{id}");
    }

    /// An element's style, place and content.
    fn content(&mut self, node: &Node) {
        self.out.push(',');
        json(&node.css, &mut self.out);
        let _ = write!(self.out, ",{},{},", N(node.at.0), N(node.at.1));
        match &node.body {
            Body::Box => self.out.push('0'),
            Body::Text(words) => {
                self.out.push('[');
                for (at, (text, x, w, face)) in words.iter().enumerate() {
                    if at > 0 {
                        self.out.push(',');
                    }
                    self.out.push('[');
                    json(text, &mut self.out);
                    let _ = write!(self.out, ",{},{},{face}]", N(*x), N(*w));
                }
                self.out.push(']');
            }
            Body::Drawing(drawing) => json(drawing, &mut self.out),
            Body::Image(name) => {
                let _ = write!(self.out, "{{\"i\":\"{name:016x}\"}}");
            }
        }
        self.out.push(']');
    }

    /// Put `node` and what it holds into `parent`, before `before` (0: last).
    fn add(&mut self, node: &Node, parent: u32, before: u32) {
        self.step('+', node.id);
        let kind = match node.body {
            Body::Box => 'b',
            Body::Text(_) => 't',
            Body::Drawing(_) => 'd',
            Body::Image(_) => 'i',
        };
        let _ = write!(self.out, ",{parent},{before},\"{kind}\"");
        self.content(node);
        for child in &node.children {
            self.add(child, node.id, 0);
        }
    }

    /// Give `node` and what it holds numbers.
    fn number(&mut self, node: &mut Node) {
        self.last = self.last.wrapping_add(1).max(1);
        node.id = self.last;
        for child in &mut node.children {
            self.number(child);
        }
    }

    /// Make `old`, the elements in `parent`, `new`, and answer them.
    fn children(&mut self, old: Vec<Node>, mut new: Vec<Node>, parent: u32) -> Vec<Node> {
        let places: HashMap<u64, usize> = new.iter().enumerate().map(|(i, n)| (n.key, i)).collect();
        // The old ones that stay, by their place now, in their old order.
        let mut kept: Vec<Option<Node>> = Vec::new();
        kept.resize_with(new.len(), || None);
        let mut order: Vec<usize> = Vec::new();
        for node in old {
            let same = places.get(&node.key).copied().filter(|&i| {
                new.get(i).is_some_and(|new| {
                    std::mem::discriminant(&new.body) == std::mem::discriminant(&node.body)
                })
            });
            match same.and_then(|i| kept.get_mut(i).map(|slot| (i, slot))) {
                Some((i, slot @ None)) => {
                    *slot = Some(node);
                    order.push(i);
                }
                _ => {
                    self.step('-', node.id);
                    self.out.push(']');
                }
            }
        }
        let still = rising(&order);
        let mut before = 0;
        for at in (0..new.len()).rev() {
            let (Some(node), Some(was)) = (new.get_mut(at), kept.get_mut(at)) else {
                continue;
            };
            match was.take() {
                Some(was) => {
                    node.id = was.id;
                    if still.binary_search(&at).is_err() {
                        self.step('<', node.id);
                        let _ = write!(self.out, ",{before}]");
                    }
                    if was.css != node.css || was.body != node.body {
                        self.step('=', node.id);
                        self.content(node);
                    } else if was.at != node.at {
                        self.step('@', node.id);
                        let _ = write!(self.out, ",{},{}]", N(node.at.0), N(node.at.1));
                    }
                    let children = std::mem::take(&mut node.children);
                    node.children = self.children(was.children, children, node.id);
                }
                None => {
                    self.number(node);
                    self.add(node, parent, before);
                }
            }
            before = node.id;
        }
        new
    }
}

/// The longest part of `order` that already rises, sorted: what need not
/// move.
fn rising(order: &[usize]) -> Vec<usize> {
    // For each length, the place in `order` of the smallest end.
    let mut ends: Vec<usize> = Vec::new();
    let mut previous: Vec<Option<usize>> = Vec::with_capacity(order.len());
    let value = |at: usize| order.get(at).copied().unwrap_or(usize::MAX);
    for (at, &one) in order.iter().enumerate() {
        let length = ends.partition_point(|&end| value(end) < one);
        previous.push(length.checked_sub(1).and_then(|l| ends.get(l).copied()));
        match ends.get_mut(length) {
            Some(end) => *end = at,
            None => ends.push(at),
        }
    }
    let mut out = Vec::new();
    let mut at = ends.last().copied();
    while let Some(here) = at {
        out.push(value(here));
        at = previous.get(here).copied().flatten();
    }
    out.reverse();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(key: u64, x: f32) -> Node {
        Node {
            key,
            id: 0,
            at: (x, 0.0),
            css: String::new(),
            body: Body::Box,
            children: Vec::new(),
        }
    }

    #[test]
    fn what_did_not_change_is_not_sent_and_what_moved_is_a_place() {
        let mut page = Page::default();
        let first = page.turn_into(vec![node(1, 0.0), node(2, 5.0)]);
        assert_eq!(
            first,
            r#"["+",1,0,0,"b","",5,0,0],["+",2,0,1,"b","",0,0,0]"#
        );
        assert_eq!(page.turn_into(vec![node(1, 0.0), node(2, 5.0)]), "");
        assert_eq!(
            page.turn_into(vec![node(1, 0.0), node(2, 6.5)]),
            r#"["@",1,6.5,0]"#
        );
        // One goes, one comes between, and one is raised over the rest.
        assert_eq!(
            page.turn_into(vec![node(3, 1.0), node(2, 6.5)]),
            r#"["-",2],["+",3,0,1,"b","",1,0,0]"#
        );
        assert_eq!(
            page.turn_into(vec![node(2, 6.5), node(3, 1.0)])
                .matches("\"<\"")
                .count(),
            1
        );
    }

    #[test]
    fn the_longest_rising_part_stays() {
        assert_eq!(rising(&[0, 1, 2]), [0, 1, 2]);
        assert_eq!(rising(&[3, 0, 1, 2]), [0, 1, 2]);
        assert_eq!(rising(&[2, 1, 0]).len(), 1);
        assert_eq!(rising(&[]), Vec::<usize>::new());
    }

    #[test]
    fn a_pages_text_is_never_its_markup() {
        let mut out = String::new();
        json("</script>\"\\\n&é", &mut out);
        assert_eq!(out, "\"\\u003c/script\\u003e\\\"\\\\\\u000a\\u0026é\"");
        assert_eq!(
            format!("{} {} {}", N(-0.001), N(1.5), N(f32::NAN)),
            "0 1.5 0"
        );
    }
}
