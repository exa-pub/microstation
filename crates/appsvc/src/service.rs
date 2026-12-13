//! [`AppService`]: the facade the station holds, as one object-safe trait.

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::String;
use core::convert::Infallible;

use apprt::Event;
use async_trait::async_trait;
use embassy_futures::select::select;
use shell::{ByteSink, ByteSource, EnvError, EnvResult, SourceLang};
use vfs::OpenFlags;

use crate::manager::{AppEvent, ScreenApp, Service, SurfaceState};
use crate::platform::Platform;
use crate::shared::{AppShared, Ticket};

/// Everything the station needs from the app service. `Service<P>` implements it; the station
/// keeps an `Rc<dyn AppService>` and
///
/// * spawns [`AppService::run`] as a task on the executor of the UI and the shell,
/// * delegates the five app methods of its `shell::ShellEnv` (same names, same
///   signatures) and `DeviceNodes::proc_read("apps", ..)` to it,
/// * reports the UI's app surface and forwards input,
/// * turns [`AppEvent`]s into `uimodel::Model::Home` updates, navigation and toasts.
///
/// All methods must be called from that one executor (the type is not `Send`).
#[async_trait(?Send)]
pub trait AppService {
    // ---- shell operations: semantics of `shell::ShellEnv`

    /// `build SRC`: compile on the build server. `src` streams the source, `wasm` receives
    /// the module, `log` receives the compiler diagnostics or, on success, a one-line summary
    /// (size, memory, imports). `Ok(false)`: the source does not build (diagnostics were
    /// written); `Err`: the build server could not be used.
    async fn build(
        &self,
        name: &str,
        lang: SourceLang,
        src: &mut dyn ByteSource,
        wasm: &mut dyn ByteSink,
        log: &mut dyn ByteSink,
    ) -> EnvResult<bool>;

    /// `run APP.wasm [args...]`: start the app in the foreground (replacing a foreground app
    /// that is running), forward what it logs to `stdout`, and return its exit status when it
    /// ends: the code of `exit(code)`, 0 for a return from `main`, 124 watchdog, 134 panic,
    /// 137 killed, 139 trap or fault; the reason is the last line written. The arguments are
    /// joined with single spaces into the app's argument string. Dropping the future stops
    /// the app. `Err`: the app could not be started (the text says why).
    async fn app_run(
        &self,
        path: &str,
        args: &[String],
        stdout: &mut dyn ByteSink,
    ) -> EnvResult<i32>;

    /// `stop APP`: stop a running app by name, file name or path, and wait until it is gone.
    /// Stopping the home app leaves the built-in clock until `home set` is used again.
    async fn app_stop(&self, name: &str) -> EnvResult<()>;

    /// `home set APP.wasm`: make an app the home screen (checked now, stored, started when the
    /// home screen shows). An empty path, `default` or `clock` selects the built-in clock.
    async fn home_set(&self, path: &str) -> EnvResult<()>;

    /// `home show`: path of the home app, empty for the built-in clock.
    async fn home_get(&self) -> EnvResult<String>;

    /// Text of `/proc/apps` (what the `apps` command prints): one line per loaded app with
    /// state, memory, CPU share, fuel and frames; the home setting; how recent runs ended;
    /// the last log lines.
    fn proc_apps(&self, out: &mut String);

    // ---- lifecycle, driven by the station

    /// Where the app on screen may draw: `uimodel::Frontend::app_surface()`, passed on whenever it
    /// changes (rectangle, generation, or `None` while another route, a toast or a dialog
    /// covers it). Call it with `None` *before* the UI paints over the area when possible;
    /// a new generation makes the service repaint the whole rectangle.
    fn surface(&self, surface: Option<SurfaceState>);

    /// A touch in screen coordinates (`uimodel::Action::AppTouch`). Delivered to the app that
    /// owns a visible surface, translated to its coordinates; dropped otherwise.
    fn touch(&self, phase: uimodel::TouchPhase, x: i16, y: i16);

    /// A key edge for the app on screen.
    fn key(&self, key: uimodel::Key, down: bool);

    /// Start an app in the foreground on the user's behalf (not attached to a shell
    /// command). Failures arrive as [`AppEvent::LaunchFailed`].
    fn launch(&self, path: &str, arg: &str);

    /// The app that owns the surface right now, if any.
    fn screen(&self) -> Option<ScreenApp>;

    /// `false` takes the speaker and the microphone away from apps at once (before
    /// dictation, a call, the acoustic receiver); `true` gives them back.
    fn set_audio_enabled(&self, enabled: bool);

    /// While `true`, every app gets the background CPU share (a call is running, ...).
    fn set_system_busy(&self, busy: bool);

    /// Memory is needed: unload the home app if it is not on screen (it is loaded again when
    /// the home screen shows).
    fn trim(&self);

    /// The next event for the UI, if one is waiting.
    fn poll_event(&self) -> Option<AppEvent>;

    /// Waits for the next event. Cancel-safe.
    async fn next_event(&self) -> AppEvent;

    /// The service's task: runs apps, the supervisor and the audio player. Never returns;
    /// dropping the future stops every app.
    async fn run(&self) -> Infallible;
}

/// Stops the app of a run when the future that follows it is dropped.
struct RunGuard<'a, P: Platform> {
    svc: &'a Service<P>,
    ticket: Rc<Ticket>,
    armed: bool,
}

impl<P: Platform> Drop for RunGuard<'_, P> {
    fn drop(&mut self) {
        if self.armed {
            self.svc.cancel(&self.ticket);
        }
    }
}

/// Copies log bytes from `cursor` on to `out`. Returns the bytes forwarded.
async fn pump(app: &AppShared, cursor: &mut u64, out: &mut dyn ByteSink) -> Result<usize, ()> {
    let mut buf = [0u8; 256];
    let (skipped, n) = app.log.borrow().read(*cursor, &mut buf);
    if skipped > 0 {
        let mut note = String::new();
        let _ = core::fmt::write(
            &mut note,
            format_args!("[{skipped} bytes of output were lost]\n"),
        );
        out.write_all(note.as_bytes()).await.map_err(|_| ())?;
    }
    *cursor += skipped + n as u64;
    if n > 0 {
        out.write_all(&buf[..n]).await.map_err(|_| ())?;
    }
    Ok(n)
}

#[async_trait(?Send)]
impl<P: Platform> AppService for Service<P> {
    async fn build(
        &self,
        name: &str,
        lang: SourceLang,
        src: &mut dyn ByteSource,
        wasm: &mut dyn ByteSink,
        log: &mut dyn ByteSink,
    ) -> EnvResult<bool> {
        self.build_impl(name, lang, src, wasm, log).await
    }

    async fn app_run(
        &self,
        path: &str,
        args: &[String],
        stdout: &mut dyn ByteSink,
    ) -> EnvResult<i32> {
        let arg = args.join(" ");
        let ticket = self.start(path, &arg, false);
        let mut guard = RunGuard {
            svc: self,
            ticket: ticket.clone(),
            armed: true,
        };
        // Read the log of every app of the run to its end, in order.
        let mut index = 0;
        let mut cursor = 0u64;
        loop {
            let seen = self.watch.gen();
            let app = ticket.apps.borrow().get(index).cloned();
            let Some(app) = app else {
                let done = ticket.done.borrow().clone();
                match done {
                    Some(result) => {
                        guard.armed = false;
                        return result.map(|e| e.code).map_err(EnvError);
                    }
                    None => {
                        self.watch.changed(seen).await;
                        continue;
                    }
                }
            };
            let log_seen = app.log_watch.gen();
            let ended = app.ended.get();
            match pump(&app, &mut cursor, stdout).await {
                Ok(0) if ended => {
                    index += 1;
                    cursor = 0;
                }
                Ok(0) => {
                    select(app.log_watch.changed(log_seen), self.watch.changed(seen)).await;
                }
                Ok(_) => {}
                Err(()) => {
                    // Nobody reads the output any more (`run app | head -1`): like SIGPIPE,
                    // the app goes away with its reader.
                    drop(guard);
                    return Ok(141);
                }
            }
        }
    }

    async fn app_stop(&self, name: &str) -> EnvResult<()> {
        self.stop(name).await.map_err(EnvError)
    }

    async fn home_set(&self, path: &str) -> EnvResult<()> {
        self.set_home(path).await.map_err(EnvError)
    }

    async fn home_get(&self) -> EnvResult<String> {
        Ok(self.home_path())
    }

    fn proc_apps(&self, out: &mut String) {
        self.proc_text(out);
    }

    fn surface(&self, surface: Option<SurfaceState>) {
        self.set_surface(surface);
    }

    fn touch(&self, phase: uimodel::TouchPhase, x: i16, y: i16) {
        self.deliver(match phase {
            uimodel::TouchPhase::Down => Event::TouchDown { x, y },
            uimodel::TouchPhase::Move => Event::TouchMove { x, y },
            uimodel::TouchPhase::Up | uimodel::TouchPhase::Cancel => Event::TouchUp { x, y },
        });
    }

    fn key(&self, key: uimodel::Key, down: bool) {
        self.deliver(Self::key_event(key, down));
    }

    fn launch(&self, path: &str, arg: &str) {
        self.start(path, arg, true);
    }

    fn screen(&self) -> Option<ScreenApp> {
        self.screen_app()
    }

    fn set_audio_enabled(&self, enabled: bool) {
        self.set_audio(enabled);
    }

    fn set_system_busy(&self, busy: bool) {
        self.set_busy(busy);
    }

    fn trim(&self) {
        self.trim_now();
    }

    fn poll_event(&self) -> Option<AppEvent> {
        self.take_event()
    }

    async fn next_event(&self) -> AppEvent {
        self.wait_event().await
    }

    async fn run(&self) -> Infallible {
        self.run_forever().await
    }
}

/// A VFS file as the byte source of [`AppService::build`].
struct FileSource(vfs::File);

#[async_trait(?Send)]
impl ByteSource for FileSource {
    async fn read(&mut self, buf: &mut [u8]) -> shell::IoResult<usize> {
        Ok(self.0.read(buf).await?)
    }
}

/// A VFS file as the byte sink of [`AppService::build`].
struct FileSink<'f>(&'f vfs::File);

#[async_trait(?Send)]
impl ByteSink for FileSink<'_> {
    async fn write_all(&mut self, data: &[u8]) -> shell::IoResult<()> {
        Ok(self.0.write_all(data).await?)
    }
}

impl<P: Platform> Service<P> {
    /// The whole of `build` for callers that are not the shell (the shell's builtin does the
    /// file handling itself and calls [`AppService::build`]): compiles `src_path` (`.rs` or
    /// `.c`) into `out_path` (default: the source path with `.wasm`), replacing the output
    /// atomically and only on success. Diagnostics and the summary go to `log`.
    pub async fn build_file(
        &self,
        src_path: &str,
        out_path: Option<&str>,
        log: &mut dyn ByteSink,
    ) -> EnvResult<bool> {
        let src_path = vfs::path::normalize(src_path);
        let lang = if src_path.ends_with(".rs") {
            SourceLang::Rust
        } else if src_path.ends_with(".c") {
            SourceLang::C
        } else {
            return Err(EnvError(alloc::format!(
                "{src_path}: unknown source type (expected .rs or .c)"
            )));
        };
        let out_path = match out_path {
            Some(p) => vfs::path::normalize(p),
            None => {
                let stem = src_path.rsplit_once('.').map_or(&*src_path, |(s, _)| s);
                alloc::format!("{stem}.wasm")
            }
        };
        let fs_err = |p: &str, e: vfs::Error| EnvError(alloc::format!("{p}: {e}"));
        let src = self
            .vfs
            .open(&src_path, OpenFlags::READ)
            .await
            .map_err(|e| fs_err(&src_path, e))?;
        let tmp = alloc::format!("{out_path}.build~");
        let out = self
            .vfs
            .open(&tmp, OpenFlags::CREATE_TRUNC)
            .await
            .map_err(|e| fs_err(&out_path, e))?;
        let name = String::from(vfs::path::basename(&src_path));
        let mut source = FileSource(src);
        let result = self
            .build_impl(&name, lang, &mut source, &mut FileSink(&out), log)
            .await;
        let closed = out.close().await;
        match (result, closed) {
            (Ok(true), Ok(())) => match self.vfs.rename(&tmp, &out_path).await {
                Ok(()) => Ok(true),
                Err(e) => {
                    let _ = self.vfs.remove(&tmp).await;
                    Err(fs_err(&out_path, e))
                }
            },
            (Ok(true), Err(e)) => {
                let _ = self.vfs.remove(&tmp).await;
                Err(fs_err(&out_path, e))
            }
            (other, _) => {
                let _ = self.vfs.remove(&tmp).await;
                other
            }
        }
    }
}
