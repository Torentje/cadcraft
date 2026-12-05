//! 3DORBIT's pivot sits at the drawing's own elevation when the drawing is only a terrain
//! surface: 3D faces or a polyface mesh, as a TIN often comes from survey software.

use cadcraft_doc::{Common, EntityKind, Face3d, PolyfaceMesh, Space};
use cadcraft_engine::Session;
use cadcraft_geom::Vec3;
use serde_json::json;

/// Far from the origin and high up, as projected (UTM) survey coordinates are.
const X: f64 = 350_000.0;
const Y: f64 = 7_450_000.0;
const Z: f64 = 3000.0;

fn corners(dz: f64) -> [Vec3; 4] {
    [Vec3::new(X, Y, Z), Vec3::new(X + 10.0, Y, Z + dz), Vec3::new(X + 10.0, Y + 10.0, Z + dz), Vec3::new(X, Y + 10.0, Z)]
}

fn pivot_z_after_orbit(s: &mut Session) -> f64 {
    s.zoom_extents().unwrap();
    s.execute("3dorbit", &json!({"preset": "swiso"})).unwrap();
    s.state().unwrap().orbit.pivot.z
}

#[test]
fn pivot_follows_a_surface_of_3d_faces() {
    let mut s = Session::new();
    let d = s.doc_mut().unwrap();
    for dz in [0.0, 20.0] {
        d.add(&Space::Model, Common::default(), EntityKind::Face3d(Face3d { corners: corners(dz), hidden_edges: 0 })).unwrap();
    }
    let z = pivot_z_after_orbit(&mut s);
    assert!((Z..=Z + 20.0).contains(&z), "pivot at Z {z}, the faces span {Z}..{}", Z + 20.0);
}

#[test]
fn pivot_follows_a_polyface_mesh() {
    let mut s = Session::new();
    let mesh = PolyfaceMesh { vertices: corners(20.0).to_vec(), faces: vec![[1, 2, 3, 4]] };
    s.doc_mut().unwrap().add(&Space::Model, Common::default(), EntityKind::PolyfaceMesh(mesh)).unwrap();
    let z = pivot_z_after_orbit(&mut s);
    assert!((Z..=Z + 20.0).contains(&z), "pivot at Z {z}, the mesh spans {Z}..{}", Z + 20.0);
}

#[test]
fn orbit_rejected_in_paper_space_layout() {
    let mut s = Session::new();
    s.execute("layout.set", &json!({"name": "Layout1"})).unwrap();
    let err = s.execute("3dorbit", &json!({"preset": "swiso"})).unwrap_err().to_string();
    assert!(err.contains("Paper space"), "expected clear paper-space message, got: {err}");
    let err_cmd = s.cmdline("3dorbit").unwrap_err().to_string();
    assert!(err_cmd.contains("Paper space"), "expected interactive paper-space message, got: {err_cmd}");
    assert!(s.state().unwrap().orbit.is_top(), "orbit must remain Top after rejected layout call");
}

#[test]
fn orbit_persists_into_active_vport_and_restores_on_open() {
    let mut s = Session::new();
    s.execute("line", &json!({"points": [[350000.0, 7450000.0, 2900.0], [350100.0, 7450100.0, 3100.0]]})).unwrap();
    s.execute("3dorbit", &json!({"preset": "swiso"})).unwrap();
    let orig = s.state().unwrap().orbit;
    assert!(!orig.is_top());
    let doc_clone = s.doc().unwrap().clone();
    let mut doc_unnorm = doc_clone;
    if let Some(t) = doc_unnorm.vports.iter_mut().find(|c| c.is_active()).and_then(|c| c.tiles.first_mut()) {
        t.view_dir = t.view_dir * 3.0;
    }
    let mut s2 = Session::new();
    s2.open_drawing(doc_unnorm, "reopened", None);
    assert!(!s2.state().unwrap().is_dirty(), "opening a clean orbited drawing must not mark it dirty");
    let restored = s2.state().unwrap().orbit;
    assert!((restored.yaw - orig.yaw).abs() < 1e-6, "yaw mismatch: {} vs {}", restored.yaw, orig.yaw);
    assert!((restored.pitch - orig.pitch).abs() < 1e-6, "pitch mismatch: {} vs {}", restored.pitch, orig.pitch);
    assert!((restored.pivot.x - orig.pivot.x).abs() < 1e-4);
    assert!((restored.pivot.y - orig.pivot.y).abs() < 1e-4);
    assert!((restored.pivot.z - orig.pivot.z).abs() < 1e-4);
}
