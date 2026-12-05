use cadcraft_doc::{Common, Drawing, EntityKind, Line, Space, VportConfig, VportTile};
use cadcraft_geom::{Vec2, Vec3};
use cadcraft_render::Orbit3d;
use serde_json::json;

fn vertical_3d_drawing(orbit: Orbit3d) -> Drawing {
    let mut d = Drawing::new_metric();
    let line = Line { a: Vec3::new(350_000.0, 7_450_000.0, 2900.0), b: Vec3::new(350_000.0, 7_450_000.0, 3100.0) };
    d.add(&Space::Model, Common::default(), EntityKind::Line(line)).unwrap();
    d.header.set_saved_view(Vec2::new(350_000.0, 7_450_000.0), 400.0);
    if !orbit.is_top() {
        let tile = VportTile {
            min: Vec2::ZERO,
            max: Vec2::new(1.0, 1.0),
            center: Vec2::new(350_000.0, 7_450_000.0),
            height: 400.0,
            aspect: 1.6,
            twist: 0.0,
            view_dir: orbit.view_direction(),
            view_target: orbit.pivot,
        };
        d.vports.push(VportConfig { name: VportConfig::ACTIVE.into(), tiles: vec![tile] });
    }
    d
}

#[test]
fn dxf_roundtrips_3d_orbit_and_preserves_view_center() {
    let orig = Orbit3d { yaw: 45.0_f64.to_radians(), pitch: 2.0_f64.sqrt().atan(), pivot: Vec3::new(350_000.0, 7_450_000.0, 3000.0) };
    let d = vertical_3d_drawing(orig);
    let dxf = cadcraft_io::write_dxf(&d);
    let reopened = cadcraft_io::read_dxf(dxf.as_bytes()).unwrap();
    let got = Orbit3d::from_drawing(&reopened);
    assert!((got.yaw - orig.yaw).abs() < 1e-6, "DXF yaw: {} vs {}", got.yaw, orig.yaw);
    assert!((got.pitch - orig.pitch).abs() < 1e-6, "DXF pitch: {} vs {}", got.pitch, orig.pitch);
    assert!((got.pivot - orig.pivot).len() < 1e-4, "DXF pivot: {:?} vs {:?}", got.pivot, orig.pivot);
    assert!(Orbit3d::from_vport(Vec3::new(f64::MAX, f64::MAX, f64::MAX), Vec3::ZERO).is_top(), "overflowing view_dir falls back to Top");
    let (center, height) = reopened.header.saved_view().expect("saved view preserved");
    assert!((center - Vec2::new(350_000.0, 7_450_000.0)).len() < 1e-4, "DXF view center shifted: {center:?}");
    assert!((height - 400.0).abs() < 1e-4);
}

#[test]
fn dwg_roundtrips_3d_orbit_and_preserves_view_center() {
    cadcraft_io::dwg_worker::allow_in_process();
    let orig = Orbit3d { yaw: (-45.0_f64).to_radians(), pitch: 2.0_f64.sqrt().atan(), pivot: Vec3::new(350_000.0, 7_450_000.0, 3000.0) };
    let d = vertical_3d_drawing(orig);
    let dwg = cadcraft_io::write_with(&d, "pit.dwg", &cadcraft_io::SaveOptions::default()).unwrap();
    let reopened = cadcraft_io::read(&dwg, "pit.dwg").unwrap();
    let got = Orbit3d::from_drawing(&reopened);
    assert!((got.yaw - orig.yaw).abs() < 1e-5, "DWG yaw: {} vs {}", got.yaw, orig.yaw);
    assert!((got.pitch - orig.pitch).abs() < 1e-5, "DWG pitch: {} vs {}", got.pitch, orig.pitch);
    assert!((got.pivot - orig.pivot).len() < 1e-3, "DWG pivot: {:?} vs {:?}", got.pivot, orig.pivot);
}

#[test]
fn png_and_pdf_export_follow_saved_3d_orbit() {
    let plan = vertical_3d_drawing(Orbit3d::default());
    let front = Orbit3d { yaw: 0.0, pitch: std::f64::consts::FRAC_PI_2, pivot: Vec3::new(350_000.0, 7_450_000.0, 3000.0) };
    let orbited = vertical_3d_drawing(front);

    // Direct PNG export
    let png_plan = cadcraft_io::png(&plan, &Space::Model, 200, 200).unwrap();
    let png_orbit = cadcraft_io::png(&orbited, &Space::Model, 200, 200).unwrap();
    assert_ne!(png_plan, png_orbit, "PNG export must reflect active 3D orbit");

    // Plotter PNG export
    let plot_png_plan = cadcraft_io::plotter::plot(&plan, &Space::Model, &json!({"output": "png", "resolution": 72})).unwrap();
    let plot_png_orbit = cadcraft_io::plotter::plot(&orbited, &Space::Model, &json!({"output": "png", "resolution": 72})).unwrap();
    assert_ne!(plot_png_plan, plot_png_orbit, "Plotter PNG must reflect active 3D orbit");

    // Direct PDF export (uncompressed so vector coordinates can be compared directly)
    let pdf_opts = cadcraft_io::pdf::PdfOptions { compress: false, ..cadcraft_io::pdf::PdfOptions::default() };
    let pdf_plan = cadcraft_io::pdf::pdf(&plan, &Space::Model, &pdf_opts).unwrap();
    let pdf_orbit = cadcraft_io::pdf::pdf(&orbited, &Space::Model, &pdf_opts).unwrap();
    assert_ne!(pdf_plan, pdf_orbit, "PDF export must reflect active 3D orbit");
}
