use super::transform::{delta_of, transform_entities_uncoupled};
use super::{
    Accept, Entity, EntityKind, Handle, Input, Interactive, Mat3, Prompt, Result, SelectKind, SelectMode, Session, Step, Value, Vec2, bad, json,
    line, points_param,
};
use crate::select::SelectArea;
use cadcraft_geom::Arc;

/// The 2D shape of a STRETCH selection area in projected view coordinates.
#[derive(Clone)]
enum StretchShape {
    Box(cadcraft_geom::Bounds2),
    Polygon(Vec<Vec2>),
}

/// An area whose vertices STRETCH moves: a window's box, or a polygon closed back to its first
/// point, paired with the [`cadcraft_render::Orbit3d`] active when the area was selected.
#[derive(Clone)]
struct StretchArea {
    shape: StretchShape,
    orbit: cadcraft_render::Orbit3d,
}

impl StretchArea {
    /// Construct a rectangular stretch area selected under `orbit`.
    fn r#box(bx: cadcraft_geom::Bounds2, orbit: cadcraft_render::Orbit3d) -> Self {
        Self { shape: StretchShape::Box(bx), orbit }
    }

    /// Construct a polygonal stretch area selected under `orbit`.
    fn polygon(poly: Vec<Vec2>, orbit: cadcraft_render::Orbit3d) -> Self {
        Self { shape: StretchShape::Polygon(poly), orbit }
    }

    /// Convert a [`SelectArea`] captured in `orbit` into a [`StretchArea`].
    fn from_select(area: SelectArea, orbit: cadcraft_render::Orbit3d) -> Self {
        match area {
            SelectArea::Box(bx) => Self::r#box(bx, orbit),
            SelectArea::Polygon(poly) => Self::polygon(poly, orbit),
        }
    }

    /// True when 3D world point `p` projects inside this stretch area under its stored orbit.
    fn contains(&self, p: cadcraft_geom::Vec3) -> bool {
        let q = self.orbit.project(p);
        match &self.shape {
            StretchShape::Box(bx) => bx.contains(q),
            StretchShape::Polygon(poly) => cadcraft_geom::point_in_polygon(poly, q),
        }
    }
}

/// Add to `hs` the multilines in the edit space that a selection can take there (visible, and
/// inside an MSPACE viewport not on a layer frozen in it) with a control vertex inside `area`. A
/// crossing selection tests the drawn element lines, which sit away from the control vertices by
/// the multiline's scale, so a small area around a vertex alone would miss them.
fn add_mline_vertex_hits(s: &Session, area: &StretchArea, hs: &mut Vec<Handle>) {
    let Some(d) = s.try_doc() else { return };
    let space = s.space();
    let Some(store) = d.space(&space) else { return };
    let frozen = s.viewport_frozen();
    for e in store.iter() {
        if let EntityKind::MLine(m) = &e.kind
            && crate::select::selectable(d, &space, e, frozen)
            && !hs.contains(&e.handle)
            && m.vertices.iter().any(|v| area.contains(v.p))
        {
            hs.push(e.handle);
        }
    }
}

/// The bulge that keeps an arc's height (bulge * chord / 2) when its chord changes length; none
/// once the chord collapses to a point or overflows, which has no valid arc left to keep.
fn keep_height(bulge: f64, old_chord: f64, new_chord: f64) -> f64 {
    if !bulge.is_finite() || !new_chord.is_finite() || new_chord <= 1e-12 {
        0.0
    } else if old_chord.is_finite() {
        let scaled = bulge * (old_chord / new_chord);
        if scaled.is_finite() { scaled } else { 0.0 }
    } else {
        bulge
    }
}

/// Move the vertices of `e` that lie inside any of the areas `wins` by `d` (STRETCH).
fn stretch_entity(e: &mut Entity, wins: &[StretchArea], d: Vec2) {
    stretch_entity_with_mode(e, wins, d, false);
}

/// Interactive preview variant of [`stretch_entity`] that caps costly spline refits on large splines.
fn stretch_entity_preview(e: &mut Entity, wins: &[StretchArea], d: Vec2) {
    stretch_entity_with_mode(e, wins, d, true);
}

fn stretch_entity_with_mode(e: &mut Entity, wins: &[StretchArea], d: Vec2, for_preview: bool) {
    let inside3 = |p: cadcraft_geom::Vec3| wins.iter().any(|a| a.contains(p));
    let mv = |p: &mut cadcraft_geom::Vec3| {
        if inside3(*p) {
            p.x += d.x;
            p.y += d.y;
        }
    };
    match &mut e.kind {
        EntityKind::Line(l) => {
            mv(&mut l.a);
            mv(&mut l.b);
        }
        EntityKind::LwPolyline(pl) => {
            let elev = pl.elevation;
            let has_bulge = pl.vertices.iter().any(|v| v.bulge != 0.0);
            let old: Vec<Vec2> = if has_bulge { pl.vertices.iter().map(|v| v.p).collect() } else { Vec::new() };
            let mut moved = if has_bulge { Vec::with_capacity(pl.vertices.len()) } else { Vec::new() };
            for v in &mut pl.vertices {
                let m = inside3(v.p.to3(elev));
                if m {
                    v.p += d;
                }
                if has_bulge {
                    moved.push(m);
                }
            }
            if has_bulge {
                // An arc segment keeps its height (bulge * chord / 2) when one endpoint moves.
                let n = pl.vertices.len();
                let segs = if pl.closed { n } else { n.saturating_sub(1) };
                for i in 0..segs {
                    let j = (i + 1) % n;
                    if !(moved.get(i).copied().unwrap_or(false) ^ moved.get(j).copied().unwrap_or(false)) {
                        continue;
                    }
                    let (Some(a0), Some(b0), Some(b1)) = (old.get(i), old.get(j), pl.vertices.get(j).map(|v| v.p)) else { continue };
                    if let Some(v) = pl.vertices.get_mut(i)
                        && v.bulge != 0.0
                    {
                        v.bulge = keep_height(v.bulge, a0.dist(*b0), v.p.dist(b1));
                    }
                }
            }
        }
        EntityKind::MLine(m) => m.vertices.iter_mut().for_each(|v| mv(&mut v.p)),
        EntityKind::Polyline3d(pl) => {
            pl.points.iter_mut().for_each(mv);
        }
        EntityKind::Arc(a) => {
            // Move endpoints inside the area while preserving arc height (bulge * chord / 2);
            // the centre alone moves nothing. Collapsing one end onto the other leaves the arc unchanged.
            let g = Arc::new(a.center.xy(), a.radius, a.start, a.end);
            let (s0, e0) = (g.start_point(), g.end_point());
            let (s_in, e_in) = (inside3(s0.to3(a.center.z)), inside3(e0.to3(a.center.z)));
            let (s1, e1) = (if s_in { s0 + d } else { s0 }, if e_in { e0 + d } else { e0 });
            if s_in && e_in {
                // Both ends move: the arc moves whole (a full sweep has no chord to rebuild from).
                (a.center.x, a.center.y) = (a.center.x + d.x, a.center.y + d.y);
            } else if (s_in || e_in)
                && s0.dist(e0) > 1e-12
                && let Some((r, _)) =
                    cadcraft_geom::bulge_to_arc(s1, e1, keep_height(cadcraft_geom::arc_to_bulge(g.sweep()), s0.dist(e0), s1.dist(e1)))
                && r.center.is_finite()
                && r.radius.is_finite()
                && r.start.is_finite()
                && r.end.is_finite()
            {
                (a.center.x, a.center.y) = (r.center.x, r.center.y);
                (a.radius, a.start, a.end) = (r.radius, r.start, r.end);
            }
        }
        // Control points inside the area move.
        EntityKind::Spline(sp) if sp.fit.is_empty() => sp.control.iter_mut().filter(|p| inside3(p.to3(0.0))).for_each(|p| *p += d),
        // A spline built from fit points: move fit points inside the area and refit (keeping fit data),
        // or translate whole when all fit points lie inside. Cap O(N^3) refit during interactive preview.
        EntityKind::Spline(sp) => {
            if sp.fit.iter().all(|p| inside3(p.to3(0.0))) {
                sp.transform(&Mat3::translate(d));
            } else if sp.fit.iter().any(|p| inside3(p.to3(0.0))) && (!for_preview || sp.fit.len() <= 200) {
                let fit: Vec<Vec2> = sp.fit.iter().map(|p| if inside3(p.to3(0.0)) { *p + d } else { *p }).collect();
                *sp = sp.refit(&fit, sp.closed);
            }
        }
        EntityKind::Solid(so) | EntityKind::Trace(so) => so.corners.iter_mut().for_each(mv),
        EntityKind::Dimension(dm) => {
            for p in [&mut dm.p13, &mut dm.p14, &mut dm.defpt, &mut dm.text_mid] {
                mv(p);
            }
            dm.block = None;
        }
        k => {
            let g = k.grips();
            let elev = match &*k {
                EntityKind::Insert(i) => i.insert.z,
                other => cadcraft_render::entity_elevation(other),
            };
            if g.first().is_some_and(|p| inside3(p.to3(elev))) {
                k.transform(&Mat3::translate(d));
            }
        }
    }
}

pub(super) fn run_stretch(s: &mut Session, p: &Value) -> Result<Value> {
    let d = delta_of("stretch", p)?;
    let space = s.space();
    let orbit = cadcraft_render::Orbit3d::default();
    let listed = |key: &str, least: usize| -> Result<Option<Vec<Vec2>>> {
        let Some(pts) = points_param(p, key) else { return Ok(None) };
        if pts.len() < least || pts.len() > crate::select::MAX_MODE_POINTS || pts.iter().any(|q| !q.is_finite()) {
            return Err(bad("stretch", format!("`{key}` needs {least} to {} finite points", crate::select::MAX_MODE_POINTS)));
        }
        Ok(Some(pts))
    };
    // A fence marks no area: the objects it crosses move whole.
    if let Some(fence) = listed("fence", 2)? {
        let hs = if orbit.is_top() || matches!(space, cadcraft_doc::Space::Paper(_)) {
            crate::select::select_fence_crossings_in(&*s.pick_doc()?, &space, s.viewport_frozen(), &fence)
        } else {
            crate::select::select_fence_in_orbit(&*s.pick_doc()?, &space, s.viewport_frozen(), orbit, &fence)
        };
        if d == Vec2::ZERO {
            return Ok(json!({ "stretched": 0 }));
        }
        let moved = transform_entities_uncoupled(s, &hs, &Mat3::translate(d), false)?;
        return Ok(json!({ "stretched": moved.len() }));
    }
    let (mut hs, area) = if let Some(poly) = listed("polygon", 3)? {
        (crate::select::select_polygon_in_orbit(&*s.pick_doc()?, &space, s.viewport_frozen(), orbit, &poly, true), StretchArea::polygon(poly, orbit))
    } else {
        let w = points_param(p, "window").ok_or_else(|| bad("stretch", "`window` [[x,y],[x,y]], `polygon` or `fence` is required"))?;
        let (Some(a), Some(b)) = (w.first(), w.get(1)) else { return Err(bad("stretch", "window needs 2 corners")) };
        let bx = cadcraft_geom::Bounds2::new(*a, *b);
        (crate::select::select_window_in_orbit(&*s.pick_doc()?, &space, s.viewport_frozen(), orbit, bx, true), StretchArea::r#box(bx, orbit))
    };
    if d == Vec2::ZERO {
        return Ok(json!({ "stretched": 0 }));
    }
    add_mline_vertex_hits(s, &area, &mut hs);
    hs.retain(|h| !crate::cmd::curves::is_locked(s, *h));
    // An image moves whole when its one grip is in the area: a locked position refuses the whole
    // edit then, instead of moving it or dropping it from a mixed selection. A window that merely
    // selects the image does not move it, so it does not refuse that edit.
    let mut moving = Vec::new();
    {
        let doc = s.doc()?;
        for h in &hs {
            let Some(e) = doc.entity(*h) else { continue };
            if let EntityKind::Image(img) = &e.kind && area.contains(img.insert) {
                moving.push(*h);
            }
        }
    }
    crate::image_lock::refuse_moved(s, &moving, false)?;
    let doc = s.doc_mut()?;
    let areas = [area];
    for h in &hs {
        doc.modify_entity(*h, |e| stretch_entity(e, &areas, d))?;
    }
    Ok(json!({ "stretched": hs.len() }))
}

#[derive(Clone, Copy, Default, PartialEq)]
enum StretchPhase {
    #[default]
    Select,
    Base,
    Displacement,
    Second,
}

/// STRETCH: "Select objects" repeats until Enter. Crossing windows (implied right to left, or after
/// `C`), windows (left to right, or after `W`) and polygons (`CP`, `WP`) select objects and mark
/// the area whose vertices move; objects picked one at a time (or by a fence, `F`, or
/// All/Last/Previous) move whole. A pickfirst selection skips "Select objects": the windows that
/// selected it with no command running mark the area, and its picked objects move whole. Then
/// the base point or Displacement, and the second point.
#[derive(Default)]
pub(super) struct StretchM {
    phase: StretchPhase,
    objs: Vec<Handle>,
    /// Objects selected without a window: they move whole.
    whole: Vec<Handle>,
    /// The selection windows and polygons: vertices inside any of them move.
    windows: Vec<StretchArea>,
    /// For a pickfirst selection, the windows that selected each object: only those move its
    /// vertices (another window over it that did not select it leaves them).
    own_windows: std::collections::HashMap<Handle, Vec<StretchArea>>,
    removing: bool,
    /// `C`, `W`, `BOX`, `CP`, `WP` or `F` was typed: the next points are that kind of selection.
    mode: Option<SelectMode>,
    /// First corner of the window being drawn.
    corner: Option<Vec2>,
    base: Option<Vec2>,
    /// The base point taken as a displacement (Enter at the second point prompt), worked out when
    /// the base point was entered: typed text is a vector, anything else the point itself. Kept
    /// here because a point refused at the second prompt changes what the session remembers.
    base_displacement: Option<Vec2>,
}

impl StretchM {
    /// The areas whose vertices of `h` move.
    fn areas(&self, h: Handle) -> &[StretchArea] {
        self.own_windows.get(&h).map_or(&self.windows, Vec::as_slice)
    }

    fn add(&mut self, s: &mut Session, hs: Vec<Handle>, whole: bool) {
        let n = hs.len();
        for h in hs {
            if self.removing {
                self.objs.retain(|o| *o != h);
                self.whole.retain(|o| *o != h);
            } else {
                if !self.objs.contains(&h) {
                    self.objs.push(h);
                }
                if whole && !self.whole.contains(&h) {
                    self.whole.push(h);
                }
            }
        }
        if n > 0 {
            s.echo(format!("{n} found, {} total", self.objs.len()));
        } else {
            s.echo("0 found");
        }
        s.set_selection(self.objs.clone());
    }

    /// Select with a typed mode that has its points. With too few (a fence of one point, a polygon
    /// of two) the mode is dropped.
    fn finish_mode(&mut self, s: &mut Session, m: SelectMode) -> Result<()> {
        let space = s.space();
        let drawing = &*s.pick_doc()?;
        let frozen = s.viewport_frozen();
        let orbit = s.edit_orbit();
        let selected = if m.kind == SelectKind::Fence && m.pts.len() >= 2 {
            if orbit.is_top() || matches!(space, cadcraft_doc::Space::Paper(_)) {
                Some(crate::select::select_fence_crossings_in(drawing, &space, frozen, &m.pts))
            } else {
                Some(crate::select::select_fence_in_orbit(drawing, &space, frozen, orbit, &m.pts))
            }
        } else {
            m.select_in_orbit(drawing, &space, frozen, orbit)
        };
        let Some(mut hs) = selected else { return Ok(()) };
        let crossing = match (m.kind, m.pts.first().zip(m.pts.get(1))) {
            (SelectKind::Crossing | SelectKind::CPolygon, _) => true,
            (SelectKind::Box, Some((a, b))) => b.x < a.x,
            _ => false,
        };
        let area = match (m.kind, m.pts.first().zip(m.pts.get(1))) {
            (SelectKind::WPolygon | SelectKind::CPolygon, _) => Some(StretchArea::polygon(m.pts, orbit)),
            (SelectKind::Window | SelectKind::Crossing | SelectKind::Box, Some((a, b))) => {
                Some(StretchArea::r#box(cadcraft_geom::Bounds2::new(*a, *b), orbit))
            }
            // A fence marks no area: what it crosses moves whole.
            _ => None,
        };
        let whole = area.is_none();
        if let (Some(a), true, false) = (&area, crossing, self.removing) {
            add_mline_vertex_hits(s, a, &mut hs);
        }
        if let (Some(a), false) = (area, self.removing) {
            self.windows.push(a);
        }
        self.add(s, hs, whole);
        Ok(())
    }

    fn select(&mut self, s: &mut Session, i: Input) -> Result<Step> {
        if let Some(mut m) = self.mode.take() {
            match &i {
                Input::Point(p) => {
                    if m.push(*p) {
                        self.finish_mode(s, m)?;
                    } else {
                        self.mode = Some(m);
                    }
                    return Ok(Step::Continue);
                }
                Input::Text(t) | Input::Keyword(t) if matches!(t.trim().to_ascii_lowercase().as_str(), "u" | "undo") => {
                    m.pts.pop();
                    self.mode = Some(m);
                    return Ok(Step::Continue);
                }
                // Enter ends a fence or closes a polygon.
                Input::Enter => {
                    self.finish_mode(s, m)?;
                    return Ok(Step::Continue);
                }
                // Anything else leaves the mode and is read as usual.
                _ => {}
            }
        }
        match i {
            Input::Point(p) => {
                let orbit = s.edit_orbit();
                match self.corner.take() {
                    Some(c) => {
                        let bx = cadcraft_geom::Bounds2::new(c, p);
                        let space = s.space();
                        let mut hs = crate::select::select_window_in_orbit(&*s.pick_doc()?, &space, s.viewport_frozen(), orbit, bx, p.x < c.x);
                        let area = StretchArea::r#box(bx, orbit);
                        if !self.removing {
                            if p.x < c.x {
                                add_mline_vertex_hits(s, &area, &mut hs);
                            }
                            self.windows.push(area);
                        }
                        self.add(s, hs, false);
                    }
                    None => {
                        let aperture = s.pixel_size() * s.settings.pickbox.max(1.0) * 1.5;
                        let space = s.space();
                        // A removal names its object (`picks_one`): the named one is found, not another lying there.
                        match s.pick_object(&space, p, aperture)? {
                            Some(h) => self.add(s, vec![h], true),
                            None => self.corner = Some(p),
                        }
                    }
                }
            }
            Input::Pick(hs) => self.add(s, hs, true),
            Input::Text(t) | Input::Keyword(t) => {
                self.corner = None;
                let d = s.doc()?;
                let space = s.space();
                let store = d.space(&space);
                let frozen = s.viewport_frozen();
                let word = t.trim().to_ascii_lowercase();
                // `_C`, `_L`: the English name, as scripts write it.
                let word = word.strip_prefix('_').unwrap_or(&word).to_string();
                if let Some(m) = SelectMode::from_keyword(&word).filter(|m| m.kind != SelectKind::Group) {
                    self.mode = Some(m);
                    return Ok(Step::Continue);
                }
                let picked = match word.as_str() {
                    "r" | "remove" => {
                        self.removing = true;
                        None
                    }
                    "a" | "add" => {
                        self.removing = false;
                        None
                    }
                    "all" => Some(
                        store
                            .map(|st| {
                                let shown = crate::select::Shown::new(d, frozen);
                                st.iter().filter(|e| shown.selectable(&space, e)).map(|e| e.handle).collect()
                            })
                            .unwrap_or_default(),
                    ),
                    "l" | "last" => Some(store.and_then(|st| crate::select::last_in(st, &space, frozen)).map(|h| vec![h]).unwrap_or_default()),
                    "p" | "previous" => {
                        let st = s.state()?;
                        Some(st.drawn_in_viewport(&st.previous_selection))
                    }
                    _ => {
                        s.echo("*Invalid selection*");
                        None
                    }
                };
                if let Some(hs) = picked {
                    self.add(s, hs, true);
                }
            }
            Input::Enter if self.corner.is_some() => self.corner = None,
            Input::Enter if self.objs.is_empty() => return Ok(Step::Done),
            Input::Enter => {
                s.remember_selection(&self.objs);
                self.phase = StretchPhase::Base;
            }
            _ => {}
        }
        Ok(Step::Continue)
    }

    fn apply(&self, s: &mut Session, d: Vec2) -> Result<Step> {
        if d == Vec2::ZERO {
            s.set_selection(Vec::new());
            return Ok(Step::Done);
        }
        // Check every object is still in the drawing before any is written: one erased while
        // STRETCH waited would otherwise leave the objects before it moved and the rest not.
        let doc = s.doc()?;
        if self.objs.iter().any(|h| doc.entity(*h).is_none()) {
            return Err(bad("stretch", "an object selected for STRETCH is gone; nothing was moved"));
        }
        let whole: Vec<Handle> = self.objs.iter().filter(|h| self.whole.contains(h)).copied().collect();
        // Preflight the whole edit before any object changes, as the JSON path does. A whole
        // selection moves an image with the object, and a window selection moves it when its one
        // grip is inside a window (`stretch_entity`): both are direct placement edits, so one
        // locked image refuses the edit here, before `transform_entities_uncoupled` or the window
        // pass changes any object. The tolerance of the completion check never authorizes a move.
        let mut moving: Vec<Handle> = Vec::new();
        for h in &self.objs {
            let Some(e) = doc.entity(*h) else { continue };
            let EntityKind::Image(img) = &e.kind else {
                continue;
            };
            let moves = self.whole.contains(h) || self.areas(*h).iter().any(|a| a.contains(img.insert));
            if moves {
                moving.push(*h);
            }
        }
        crate::image_lock::refuse_moved(s, &moving, false)?;
        transform_entities_uncoupled(s, &whole, &Mat3::translate(d), false)?;
        let doc = s.doc_mut()?;
        for h in self.objs.iter().filter(|h| !self.whole.contains(h)) {
            let locked = doc.entity(*h).and_then(|e| doc.layer(&e.common.layer)).is_some_and(|l| l.locked);
            if !locked {
                doc.modify_entity(*h, |e| stretch_entity(e, self.areas(*h), d))?;
            }
        }
        s.set_selection(Vec::new());
        Ok(Step::Done)
    }
}

impl Interactive for StretchM {
    fn holds_point(&self) -> bool {
        let shape = self.mode.as_ref().is_some_and(|m| !m.pts.is_empty());
        shape || self.corner.is_some() || !self.windows.is_empty() || !self.objs.is_empty()
    }
    fn holds_object(&self) -> bool {
        !self.objs.is_empty()
    }
    fn name(&self) -> &'static str {
        "STRETCH"
    }
    fn begin(&mut self, s: &mut Session) -> Result<Step> {
        // A pickfirst selection is stretched at once: the vertices inside the windows that
        // selected its objects move, and objects picked one at a time move whole (#832).
        let pre = s.selection();
        // Windows drawn before the drawing changed don't say what to stretch: select again.
        if !pre.is_empty()
            && s.settings.pickfirst
            && let Some(windows) = s.selection_windows()
        {
            let orbit = s.edit_orbit();
            for (area, hs) in windows {
                let area = StretchArea::from_select(area, orbit);
                for h in hs {
                    self.own_windows.entry(h).or_default().push(area.clone());
                }
            }
            self.whole = pre.iter().copied().filter(|h| !self.own_windows.contains_key(h)).collect();
            self.objs = pre;
            s.remember_selection(&self.objs);
            s.echo(format!("{} found", self.objs.len()));
            self.phase = StretchPhase::Base;
            return Ok(Step::Continue);
        }
        s.set_selection(Vec::new());
        s.echo("Select objects to stretch by crossing-window or crossing-polygon...");
        Ok(Step::Continue)
    }
    /// Returns the active interactive prompt for the current `STRETCH` phase.
    fn prompt(&self, _s: &Session) -> Prompt {
        if let (StretchPhase::Select, Some(m)) = (self.phase, &self.mode) {
            return m.prompt();
        }
        match (self.phase, self.corner) {
            (StretchPhase::Select, Some(c)) => Prompt::new("Specify opposite corner", Accept::POINT).corner(c),
            (StretchPhase::Select, None) => {
                Prompt { picks_one: self.removing, ..Prompt::new(if self.removing { "Remove objects" } else { "Select objects" }, Accept::POINT) }
            }
            (StretchPhase::Base, _) => Prompt::new("Specify base point", Accept::POINT).kw(&["Displacement"]).default("Displacement"),
            (StretchPhase::Displacement, _) => Prompt::new("Specify displacement", Accept::POINT).default("0,0").displacement(),
            (StretchPhase::Second, _) => Prompt::new("Specify second point or <use first point as displacement>", Accept::POINT).base_opt(self.base),
        }
    }
    fn input(&mut self, s: &mut Session, i: Input) -> Result<Step> {
        match (self.phase, i) {
            (StretchPhase::Select, i) => self.select(s, i),
            (StretchPhase::Base, Input::Point(p)) => {
                self.base = Some(p);
                self.base_displacement = Some(s.first_point_as_displacement(p));
                self.phase = StretchPhase::Second;
                Ok(Step::Continue)
            }
            (StretchPhase::Base, Input::Enter) => {
                self.phase = StretchPhase::Displacement;
                Ok(Step::Continue)
            }
            (StretchPhase::Base, Input::Keyword(k)) if k == "Displacement" => {
                self.phase = StretchPhase::Displacement;
                Ok(Step::Continue)
            }
            (StretchPhase::Displacement, Input::Point(p)) => self.apply(s, p),
            (StretchPhase::Displacement, Input::Enter) => Ok(Step::Done),
            (StretchPhase::Second, Input::Point(p)) => self.apply(s, p - self.base.unwrap_or(p)),
            (StretchPhase::Second, Input::Enter) => {
                let d = self.base_displacement.or(self.base).unwrap_or(Vec2::ZERO);
                self.apply(s, d)
            }
            _ => Ok(Step::Continue),
        }
    }
    fn collects_work_points(&self) -> bool {
        matches!(self.phase, StretchPhase::Base | StretchPhase::Displacement | StretchPhase::Second)
    }
    fn preview(&self, s: &Session, c: Vec2) -> Vec<EntityKind> {
        let orbit = s.edit_orbit();
        let vline = |p: Vec2, q: Vec2| -> Option<EntityKind> {
            if orbit.is_top() {
                Some(line(p, q))
            } else {
                Some(EntityKind::Line(cadcraft_doc::Line { a: orbit.unproject_view(p), b: orbit.unproject_view(q) }))
            }
        };
        let rect = |a: Vec2| -> Vec<EntityKind> {
            let (b, d) = (Vec2::new(c.x, a.y), Vec2::new(a.x, c.y));
            [vline(a, b), vline(b, c), vline(c, d), vline(d, a)].into_iter().flatten().collect()
        };
        if let (StretchPhase::Select, Some(m)) = (self.phase, &self.mode) {
            let Some(first) = m.pts.first().copied() else { return Vec::new() };
            if !matches!(m.kind, SelectKind::Fence | SelectKind::WPolygon | SelectKind::CPolygon) {
                return rect(first);
            }
            // The fence or polygon so far, on to the cursor; a polygon closes back to its start.
            let mut out: Vec<EntityKind> = m.pts.windows(2).filter_map(|w| vline(*w.first()?, *w.get(1)?)).collect();
            out.extend(m.pts.last().and_then(|l| vline(*l, c)));
            if m.kind != SelectKind::Fence && m.pts.len() >= 2 {
                out.extend(vline(c, first));
            }
            return out;
        }
        match (self.phase, self.corner, self.base) {
            (StretchPhase::Select, Some(a), _) => rect(a),
            (StretchPhase::Second, _, Some(base)) => {
                let Ok(doc) = s.doc() else { return Vec::new() };
                let m = Mat3::translate(c - base);
                let mut out: Vec<EntityKind> = self
                    .objs
                    .iter()
                    .take(500)
                    .filter_map(|h| doc.entity(*h))
                    .map(|e| {
                        let mut e = (**e).clone();
                        if self.whole.contains(&e.handle) {
                            e.kind.transform(&m);
                        } else {
                            let h = e.handle;
                            stretch_entity_preview(&mut e, self.areas(h), c - base);
                        }
                        e.kind
                    })
                    .collect();
                out.push(line(base, c));
                out
            }
            _ => Vec::new(),
        }
    }
}
