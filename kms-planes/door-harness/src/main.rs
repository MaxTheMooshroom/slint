//! Drives the home-automation doors for reference frames and timing.
//!
//! DOOR_STEPS="0 0.1 0.5": shows each door position in turn and saves the frame VKMS
//! composed to OUT_DIR/door-<position>.ppm with `kms-frame`, then quits.
//! DOOR_ANIMATE=1: opens the doors with the demo's animation, then quits.

use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, Timer};

slint::slint! {
    #[edition = "1.20"]
    export { Api, DoorHarness, Harness } from "harness.slint";
}

/// Prints Slint's debug messages, such as the repainted area that
/// `SLINT_SKIA_PARTIAL_RENDERING=log` reports.
struct StderrLogger;
impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.target().starts_with("i_slint")
    }
    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        eprintln!("{}", record.args());
    }
    fn flush(&self) {}
}

fn main() -> Result<(), slint::PlatformError> {
    log::set_logger(&StderrLogger).unwrap();
    log::set_max_level(log::LevelFilter::Debug);
    let app = Harness::new()?;
    // Fixed, so that frames compare exactly.
    // DOOR_PLANES=1: asks for a display plane for each door.
    app.global::<DoorHarness>().set_planes(std::env::var_os("DOOR_PLANES").is_some_and(|v| v == "1"));
    let api = app.global::<Api>();
    api.set_current_date(Date { year: 2026, month: 12, day: 8 });
    api.set_current_time(Time { hour: 10, minute: 30, second: 0 });

    if let Ok(steps) = std::env::var("DOOR_STEPS") {
        let steps: Vec<String> = steps.split_whitespace().map(Into::into).collect();
        let out_dir = std::env::var("OUT_DIR").unwrap_or(".".into());
        step(app.as_weak(), Rc::new(steps), 0, out_dir.into());
    } else if let Ok(position) = std::env::var("DOOR_TOGGLE") {
        // Shows the doors at a fixed position, then puts them on planes, takes them off,
        // and puts them on again, a second apart.
        app.global::<DoorHarness>().set_progress(position.parse().unwrap());
        toggle(app.as_weak(), [true, false, true, false, true].into_iter().collect());
    } else if std::env::var_os("DOOR_ANIMATE").is_some() {
        app.global::<DoorHarness>().set_progress(-1.0);
        // DOOR_WARM=1: puts the closed doors on planes and takes them off again before
        // they open, so that they keep buffers.
        if std::env::var_os("DOOR_WARM").is_some() {
            let weak = app.as_weak();
            Timer::single_shot(Duration::from_millis(500), move || {
                eprintln!("warming");
                weak.unwrap().global::<DoorHarness>().set_planes(true);
                Timer::single_shot(Duration::from_millis(500), move || {
                    eprintln!("cooling");
                    weak.unwrap().global::<DoorHarness>().set_planes(false);
                });
            });
        }
        let weak = app.as_weak();
        Timer::single_shot(Duration::from_secs(2), move || {
            eprintln!("opening");
            let app = weak.unwrap();
            // DOOR_PROMOTE=1: asks for planes once the doors start moving.
            if std::env::var_os("DOOR_PROMOTE").is_some() {
                app.global::<DoorHarness>().set_planes(true);
            }
            app.global::<DoorHarness>().set_open(true);
            // DOOR_REDRAW=<seconds>: changes the clock that long after the opening starts,
            // and four more times a quarter of a second apart, so that frames render after the doors are gone.
            if let Some(secs) = std::env::var("DOOR_REDRAW").ok().and_then(|s: String| s.parse::<f64>().ok()) {
                for minute in 31..36 {
                    let weak = app.as_weak();
                    let delay = secs + f64::from(minute - 31) * 0.25;
                    Timer::single_shot(Duration::from_secs_f64(delay), move || {
                        eprintln!("redraw");
                        weak.unwrap().global::<Api>().set_current_time(Time { hour: 10, minute, second: 0 });
                    });
                }
            }
            Timer::single_shot(Duration::from_secs(12), || {
                slint::quit_event_loop().unwrap();
            });
        });
    }
    app.run()
}

fn step(app: slint::Weak<Harness>, steps: Rc<Vec<String>>, index: usize, out_dir: std::path::PathBuf) {
    let Some(position) = steps.get(index).cloned() else {
        slint::quit_event_loop().unwrap();
        return;
    };
    app.unwrap().global::<DoorHarness>().set_progress(position.parse().unwrap());
    Timer::single_shot(Duration::from_millis(500), move || {
        let out = out_dir.join(format!("door-{position}.ppm"));
        let ok = std::process::Command::new("kms-frame").arg(&out).status().is_ok_and(|s| s.success());
        eprintln!("{position}: {}", if ok { out.display().to_string() } else { "kms-frame failed".into() });
        step(app, steps, index + 1, out_dir);
    });
}

fn toggle(app: slint::Weak<Harness>, mut states: std::collections::VecDeque<bool>) {
    Timer::single_shot(Duration::from_secs(1), move || {
        let Some(planes) = states.pop_front() else {
            slint::quit_event_loop().unwrap();
            return;
        };
        eprintln!("planes {planes}");
        app.unwrap().global::<DoorHarness>().set_planes(planes);
        toggle(app, states);
    });
}
