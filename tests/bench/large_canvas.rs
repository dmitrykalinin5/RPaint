//! Isolated 4K drawing-path microbenchmark. Run manually, never as part of normal CI.
use crate::{
    State, cairo, canvas_render,
    engine::{Brush, Color, Document},
    recovery::RecoveryStore,
    surface,
};
use std::hint::black_box;
use std::time::{Duration, Instant};

fn measure<T>(op: impl FnOnce() -> T) -> (Duration, T) {
    let t = Instant::now();
    let value = black_box(op());
    (t.elapsed(), value)
}
fn median(key: &str, values: &mut [Duration]) {
    values.sort_unstable();
    println!(
        "{key}: {:.3} ms  [min={:.3}, max={:.3}, n={}]",
        values[values.len() / 2].as_secs_f64() * 1000.0,
        values.first().unwrap().as_secs_f64() * 1000.0,
        values.last().unwrap().as_secs_f64() * 1000.0,
        values.len()
    );
}
fn memory(stage: &str) {
    let info = std::fs::read_to_string("/proc/self/status").unwrap();
    println!(
        "{}: {}",
        stage,
        info.lines()
            .filter(|l| l.starts_with("VmRSS:") || l.starts_with("VmHWM:"))
            .collect::<Vec<_>>()
            .join(", ")
    );
}
fn recovery_snapshot(doc: &Document) -> Document {
    let mut snapshot = doc.preview_clone();
    // Reproduce the 0.1.6 eager byte copy on the same renderer/runtime
    // without requiring a second Cargo build or another physical machine.
    if std::env::var_os("RPAINT_BENCH_EAGER_SNAPSHOT").is_some() {
        for l in &mut snapshot.layers {
            l.pixels = l.pixels.to_vec().into();
        }
    }
    snapshot
}
fn fixture(side: u32, layers: usize) -> Document {
    let mut doc = Document::new(side, side);
    for _ in 1..layers {
        doc.add_layer();
    }
    doc.active = 1.min(layers - 1);
    let stride = side as usize;
    for (layer, value) in doc.layers.iter_mut().zip([255, 0, 96, 173]) {
        for (i, pixel) in layer.pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let stripe = (i / stride / 128 + i % stride / 128) as u8;
            *pixel = [
                stripe,
                90,
                189,
                if value == 96 && !stripe.is_multiple_of(4) {
                    0
                } else {
                    value
                },
            ];
        }
    }
    doc
}
fn display(s: &mut State, c: &cairo::Context, zoom: f64) {
    s.zoom = zoom;
    canvas_render::draw(c, s, 12, 1.0);
    c.target().flush();
    c.status().unwrap();
}

#[test]
#[ignore = "large raster timing: requires a 900 MiB isolated memory budget"]
fn canvas_perf() {
    use std::{fs, os::unix::fs::DirBuilderExt};
    let temp = std::env::temp_dir().join(format!("rpaint-canvas-bench-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&temp).unwrap();
    let store = RecoveryStore::at(&temp).unwrap();
    let mut s = State {
        doc: fixture(4096, 3),
        ..State::default()
    };
    let clip = cairo::ImageSurface::create(cairo::Format::ARgb32, 1280, 720).unwrap();
    let c = cairo::Context::new(&clip).unwrap();
    memory("loaded 4096x4096x3");
    let (startup, ()) = measure(|| display(&mut s, &c, 1.0));
    median("first composite + draw", &mut [startup]);
    memory("first draw");
    let mut checkpoint = Vec::new();
    let mut brush = Vec::new();
    let mut zoom = Vec::new();
    let mut undo = Vec::new();
    let mut redo = Vec::new();
    let mut clone_ms = Vec::new();
    let mut worker_ms = Vec::new();
    let mut brush_while_writing = Vec::new();
    for n in 0..3 {
        let start = (128, 160 + n * 82);
        let mut from = start;
        let (elapsed, ()) = measure(|| s.doc.checkpoint());
        checkpoint.push(elapsed);
        for i in 0..6 {
            let to = (start.0 + i * 31, start.1 + i * 10);
            let (elapsed, ()) = measure(|| {
                s.doc
                    .stroke(Brush::Brush, from, to, 12, [215, 31, 202, 165]);
                s.stroke_changed(from, to, 12);
                display(&mut s, &c, 1.0);
            });
            brush.push(elapsed);
            from = to;
        }
        let (elapsed, clone) = measure(|| recovery_snapshot(&s.doc));
        clone_ms.push(elapsed);
        memory("live snapshot");
        std::thread::scope(|scope| {
            let st = &store;
            let write = scope.spawn(move || measure(|| st.write(&clone, None).unwrap()).0);
            let to = (start.0 + 200, start.1 + 60);
            let (elapsed, ()) = measure(|| {
                s.doc
                    .stroke(Brush::Brush, from, to, 12, [215, 31, 202, 165]);
                s.stroke_changed(from, to, 12);
                display(&mut s, &c, 1.0);
            });
            brush_while_writing.push(elapsed);
            worker_ms.push(write.join().unwrap());
        });
        let fresh = surface(4096, 4096, &s.doc.flatten()).unwrap();
        let pitch = 1280 * 4;
        clip.with_data(|a| {
            fresh
                .with_data(|b| {
                    for (j, row) in a.chunks_exact(pitch).enumerate() {
                        let offset = j * 4096 * 4;
                        assert!(row == &b[offset..offset + pitch], "draw mismatch row {j}");
                    }
                })
                .unwrap()
        })
        .unwrap();
        drop(fresh);
        for factor in [1.25, 2.0, 0.5, 1.0] {
            zoom.push(measure(|| display(&mut s, &c, factor)).0);
        }
        undo.push(
            measure(|| {
                assert!(s.doc.undo());
                s.changed();
                display(&mut s, &c, 1.0)
            })
            .0,
        );
        redo.push(
            measure(|| {
                assert!(s.doc.redo());
                s.changed();
                display(&mut s, &c, 1.0)
            })
            .0,
        );
    }
    memory("final");
    for (label, values) in [
        ("history checkpoint", &mut checkpoint),
        ("stroke + composite + draw", &mut brush),
        ("cached zoom", &mut zoom),
        ("undo + draw", &mut undo),
        ("redo + draw", &mut redo),
        ("recovery UI snapshot", &mut clone_ms),
        ("recovery worker write", &mut worker_ms),
        ("stroke + draw during checkpoint", &mut brush_while_writing),
    ] {
        median(label, values);
    }
    store.clear().unwrap();
    drop(store);
    fs::remove_dir_all(&temp).unwrap();
}

#[test]
#[ignore = "large raster timing: requires a 900 MiB isolated memory budget"]
fn recovery_cow_perf() {
    // Separate from Cairo and gzip: keep the previous state alive exactly
    // as a stalled checkpoint worker would, without timing its I/O or CPU.
    let large_single = std::env::var_os("RPAINT_BENCH_SINGLE_LAYER").is_some();
    let (side, layers) = if large_single { (8192, 1) } else { (4096, 4) };
    let mut doc = fixture(side, layers);
    memory("loaded fixture");
    let mut capture = Vec::new();
    let mut first = Vec::new();
    let mut second = Vec::new();
    let mut after_drop = Vec::new();
    for n in 0..5 {
        let (time, snap) = measure(|| recovery_snapshot(&doc));
        capture.push(time);
        let x = 128 + 16 * n;
        let y = 128;
        let k = (y as usize * side as usize + x as usize) * 4;
        let old: Color = snap.layers[snap.active].pixels[k..k + 4]
            .try_into()
            .unwrap();
        assert_ne!(old, [72, 81, 91, 255]);
        if n == 0 {
            memory("snapshot kept alive, no edits yet");
        }
        first.push(measure(|| doc.stroke(Brush::Pencil, (x, y), (x, y), 1, [72, 81, 91, 255])).0);
        if n == 0 {
            memory("snapshot kept alive, first changed active pixel");
        }
        second.push(
            measure(|| doc.stroke(Brush::Pencil, (x, y + 1), (x, y + 1), 1, [72, 81, 91, 255])).0,
        );
        assert_eq!(snap.layers[snap.active].pixels[k..k + 4], old);
        assert_eq!(doc.layers[doc.active].pixels[k..k + 4], [72, 81, 91, 255]);
        drop(snap);
        // No copy remains when writing after a completely finished checkpoint.
        let done = recovery_snapshot(&doc);
        drop(done);
        after_drop.push(
            measure(|| doc.stroke(Brush::Pencil, (x, y + 2), (x, y + 2), 1, [72, 81, 91, 255])).0,
        );
    }
    println!("fixture: {side}x{side}x{layers}");
    median("recovery UI snapshot", &mut capture);
    median("first changed pixel, snapshot held", &mut first);
    median("next changed pixel, snapshot held", &mut second);
    median("first changed pixel, snapshot released", &mut after_drop);
}
