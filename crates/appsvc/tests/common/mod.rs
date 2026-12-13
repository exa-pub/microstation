//! Shared test support: guests built through the build server, a rig (world + service +
//! station stand-in), input helpers and PNG snapshots.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::rc::Rc;

use appsvc::testkit::{sleep_ms, Framebuffer, Station, TestPlatform, World};
use appsvc::{AppService, Board, Config, Rect, Service};

pub fn tests_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")
}

/// Builds `sdk/examples/<name>`; `None` if it is a C example and there is no clang.
pub fn example(name: &str) -> Option<Vec<u8>> {
    buildsrv::testutil::example(name)
}

/// Builds `tests/guests/<name>`.
pub fn guest(name: &str) -> Vec<u8> {
    buildsrv::testutil::build_file(&tests_dir().join("guests").join(name))
}

/// Builds a source text.
pub fn build(source: &str) -> Vec<u8> {
    let lang = buildsrv::Lang::guess(None, source);
    match buildsrv::testutil::build(lang, source) {
        Ok(out) => out.wasm,
        Err(e) => panic!("build failed:\n{}", e.to_text()),
    }
}

/// A world, a service over it and the station stand-in.
pub struct Rig {
    pub world: World,
    pub svc: Rc<Service<TestPlatform>>,
    pub station: Station,
}

impl Rig {
    pub fn new(board: Board) -> Rig {
        Self::with(board, Config::default())
    }

    pub fn with(board: Board, cfg: Config) -> Rig {
        let world = World::new(board);
        let svc = world.service(cfg);
        let station = Station::new(&world, svc.clone());
        Rig {
            world,
            svc,
            station,
        }
    }

    /// Runs `script` next to the service and the station in virtual time.
    pub fn run<T>(&self, script: impl core::future::Future<Output = T>) -> T {
        appsvc::testkit::run_with(&self.svc, self.station.run(), script)
    }

    /// The rectangle of an app of the given kind on this board.
    pub fn rect(&self, fullscreen: bool) -> Rect {
        self.world.board.app_rect(fullscreen)
    }

    /// `/proc/apps`.
    pub fn proc(&self) -> String {
        let mut s = String::new();
        self.svc.proc_apps(&mut s);
        s
    }

    /// Tap at app coordinates of an app with surface `rect`.
    pub async fn tap(&self, rect: Rect, x: i32, y: i32) {
        let (sx, sy) = ((rect.x + x) as i16, (rect.y + y) as i16);
        self.svc.touch(uimodel::TouchPhase::Down, sx, sy);
        sleep_ms(60).await;
        self.svc.touch(uimodel::TouchPhase::Up, sx, sy);
        sleep_ms(60).await;
    }

    /// Drag along a straight line in app coordinates.
    pub async fn drag(&self, rect: Rect, from: (i32, i32), to: (i32, i32), steps: i32) {
        let at = |i: i32| {
            (
                (rect.x + from.0 + (to.0 - from.0) * i / steps) as i16,
                (rect.y + from.1 + (to.1 - from.1) * i / steps) as i16,
            )
        };
        let (x, y) = at(0);
        self.svc.touch(uimodel::TouchPhase::Down, x, y);
        for i in 1..=steps {
            sleep_ms(20).await;
            let (x, y) = at(i);
            self.svc.touch(uimodel::TouchPhase::Move, x, y);
        }
        sleep_ms(20).await;
        let (x, y) = at(steps);
        self.svc.touch(uimodel::TouchPhase::Up, x, y);
        sleep_ms(60).await;
    }

    /// Press and release a key.
    pub async fn key(&self, key: uimodel::Key) {
        self.svc.key(key, true);
        sleep_ms(80).await;
        self.svc.key(key, false);
        sleep_ms(60).await;
    }
}

/// Compares the picture with `tests/snapshots/<name>.png`.
/// `UPDATE_SNAPSHOTS=1` writes the file instead.
pub fn assert_snapshot(name: &str, fb: &Framebuffer) {
    fb.assert_snapshot(&tests_dir().join("snapshots").join(format!("{name}.png")));
}

/// Builds `tests/guests/probe.rs` with a behaviour baked in (`mode` empty: the launch
/// argument selects it), under the given app name.
pub fn probe_as(mode: &str, name: &str, fullscreen: bool) -> Vec<u8> {
    let src = std::fs::read_to_string(tests_dir().join("guests/probe.rs")).expect("probe.rs");
    let src = src
        .replace(
            "const MODE: &str = \"\";",
            &format!("const MODE: &str = \"{mode}\";"),
        )
        .replace(
            "m5app::app!(main, name = \"probe\");",
            &if fullscreen {
                format!("m5app::app!(main, name = \"{name}\", fullscreen = true);")
            } else {
                format!("m5app::app!(main, name = \"{name}\");")
            },
        );
    build(&src)
}

/// The probe guest; the launch argument selects the behaviour.
pub fn probe() -> Vec<u8> {
    probe_as("", "probe", false)
}

/// Counts the pixels of `color` inside `rect` of the picture.
pub fn count_in(fb: &Framebuffer, rect: Rect, color: u16) -> usize {
    let mut n = 0;
    for y in rect.y..rect.bottom() {
        for x in rect.x..rect.right() {
            n += (fb.pixel(x as u32, y as u32) == color) as usize;
        }
    }
    n
}

/// Builds a guest of the runtime's own test suite (`crates/apprt/tests/guests`).
pub fn guest_from_apprt(name: &str) -> Vec<u8> {
    buildsrv::testutil::build_file(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../apprt/tests/guests")
            .join(name),
    )
}
