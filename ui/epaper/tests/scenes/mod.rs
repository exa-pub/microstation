//! Every screen state as a scene: sample backend models (Russian and
//! English, made up) and a screen position. Shared by `tests/snapshots.rs` and
//! `examples/snap.rs` (which writes the PNGs and the contact sheets).
#![allow(dead_code)]

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};

use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::geometry::{OriginDimensions, Size};
use embedded_graphics_core::pixelcolor::raw::RawU16;
use embedded_graphics_core::pixelcolor::Rgb565;
use embedded_graphics_core::prelude::{Pixel, RawData};
use embedded_graphics_core::primitives::Rectangle;

use uikit::canvas::{Canvas, Surface, Target, TextRun};
use uikit::*;
use uimodel::TalkModel as Talk;
use uimodel::*;
use ui_epaper::{Ask, Call, Glass, Paper, Screen};

/// An RGB565 framebuffer.
pub struct Fb {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u16>,
}

impl Fb {
    pub fn new(w: usize, h: usize) -> Self {
        // Magenta: a pixel nobody painted stands out.
        Self {
            w,
            h,
            px: vec![0xF81F; w * h],
        }
    }

    /// One byte per pixel: 0 black, 255 white, 128 anything else.
    pub fn gray(&self) -> Vec<u8> {
        self.px
            .iter()
            .map(|&p| match p {
                0x0000 => 0,
                0xFFFF => 255,
                _ => 128,
            })
            .collect()
    }
}

impl OriginDimensions for Fb {
    fn size(&self) -> Size {
        Size::new(self.w as u32, self.h as u32)
    }
}

impl DrawTarget for Fb {
    type Color = Rgb565;
    type Error = core::convert::Infallible;

    fn draw_iter<I: IntoIterator<Item = Pixel<Rgb565>>>(
        &mut self,
        pixels: I,
    ) -> Result<(), Self::Error> {
        for Pixel(p, c) in pixels {
            if p.x >= 0 && p.y >= 0 && (p.x as usize) < self.w && (p.y as usize) < self.h {
                self.px[p.y as usize * self.w + p.x as usize] = RawU16::from(c).into_inner();
            }
        }
        Ok(())
    }

    fn fill_solid(&mut self, area: &Rectangle, color: Rgb565) -> Result<(), Self::Error> {
        let c = RawU16::from(color).into_inner();
        let x0 = area.top_left.x.max(0) as usize;
        let y0 = area.top_left.y.max(0) as usize;
        let x1 = ((area.top_left.x + area.size.width as i32).max(0) as usize).min(self.w);
        let y1 = ((area.top_left.y + area.size.height as i32).max(0) as usize).min(self.h);
        for y in y0..y1.max(y0) {
            if x1 > x0 {
                self.px[y * self.w + x0..y * self.w + x1].fill(c);
            }
        }
        Ok(())
    }
}

/// A surface that only records the lines of text drawn.
#[derive(Default)]
pub struct Texts(pub Vec<TextRun>);

impl Surface for Texts {
    fn fill(&mut self, _r: Rect, _c: Color) {}
    fn run(&mut self, _x: i32, _y: i32, _px: &[Color]) {}
    fn wants_text(&self) -> bool {
        true
    }
    fn text(&mut self, run: TextRun) {
        self.0.push(run);
    }
}

pub fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

pub fn snapshot_dir() -> PathBuf {
    crate_dir().join("snapshots")
}

/// Contact sheets and other pictures for review: under the repository's build directory.
pub fn artifacts_dir() -> PathBuf {
    let dir = crate_dir().join("../../.target/artifacts");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Write a 1-bit grayscale PNG (`gray`: 0 or 255 per pixel).
pub fn write_png_1bit(path: &Path, w: usize, h: usize, gray: &[u8]) {
    let mut packed = vec![0u8; w.div_ceil(8) * h];
    for y in 0..h {
        for x in 0..w {
            if gray[y * w + x] >= 128 {
                packed[y * w.div_ceil(8) + x / 8] |= 0x80 >> (x % 8);
            }
        }
    }
    let file = BufWriter::new(File::create(path).unwrap());
    let mut enc = png::Encoder::new(file, w as u32, h as u32);
    enc.set_color(png::ColorType::Grayscale);
    enc.set_depth(png::BitDepth::One);
    enc.set_compression(png::Compression::Best);
    enc.write_header()
        .unwrap()
        .write_image_data(&packed)
        .unwrap();
}

/// Read a 1-bit grayscale PNG as one byte per pixel (0 / 255).
pub fn read_png_1bit(path: &Path) -> Option<(usize, usize, Vec<u8>)> {
    let mut dec = png::Decoder::new(File::open(path).ok()?);
    dec.set_transformations(png::Transformations::EXPAND);
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.color_type != png::ColorType::Grayscale {
        return None;
    }
    buf.truncate(info.buffer_size());
    Some((info.width as usize, info.height as usize, buf))
}

/// Write an RGB8 PNG.
pub fn write_png_rgb(path: &Path, w: usize, h: usize, rgb: &[u8]) {
    let file = BufWriter::new(File::create(path).unwrap());
    let mut enc = png::Encoder::new(file, w as u32, h as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Best);
    enc.write_header().unwrap().write_image_data(rgb).unwrap();
}

// ---------------------------------------------------------------------------------------------
// Sample content (made up)
// ---------------------------------------------------------------------------------------------

pub const LOGIN_URL: &str = "https://cursor.com/loginDeepControl?challenge=AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_abcde&mode=login&redirectTarget=sand&supportsSelectedTeamLogin=true&uuid=123e4567-e89b-42d3-a456-426614174000";
pub const SONIC_URL: &str =
    "https://microstation.example/w#Qm9vVGhpc0lzQVB1YmxpY0tleVdpdGg0M0NoYXJzQUJDREVGR0gExampleNet-5G";

pub fn status() -> Status {
    Status {
        time: Some((14, 32)),
        date: Some((2, 9, 12)),
        wifi: WifiLevel::Bars(3),
        battery: Some(78),
        charging: false,
        cloud: CloudState::Online,
        audio: AudioState::Idle,
    }
}

pub fn networks() -> Vec<WifiNet> {
    let n = |ssid: &str, bars, secured, saved, connected| WifiNet {
        ssid: ssid.into(),
        bars,
        secured,
        saved,
        connected,
    };
    vec![
        n("ExampleNet-5G", 4, true, true, true),
        n(
            "Домашняя сеть Ивановых на втором этаже",
            3,
            true,
            false,
            false,
        ),
        n("ExampleNet", 3, true, true, false),
        n("Кофейня «Зерно» Free", 2, false, false, false),
        n("OtherNet_1234", 2, true, false, false),
    ]
}

pub fn bots() -> Vec<BotItem> {
    let b = |id, name: &str, preview: &str, unread, running| BotItem {
        id,
        name: name.into(),
        preview: preview.into(),
        age_s: None,
        unread,
        running,
        color: 0,
    };
    vec![
        b(
            1,
            "Грок",
            "Готово: залил новую заставку на станцию, посмотри!",
            2,
            false,
        ),
        b(
            2,
            "Помощник по дому и даче",
            "Напомнил про полив помидоров",
            0,
            true,
        ),
        b(
            3,
            "Code Reviewer",
            "LGTM, but please add a test for the empty case",
            1,
            false,
        ),
        b(
            4,
            "Переводчик",
            "«Утро вечера мудренее» — sleep on it",
            0,
            false,
        ),
        b(5, "Тренер", "Сегодня отдых. Завтра — ноги.", 0, false),
    ]
}

pub fn sessions() -> Vec<SessionItem> {
    let s = |id, kind, title: &str, unread| SessionItem {
        id,
        kind,
        title: title.into(),
        preview: String::new(),
        age_s: None,
        unread,
    };
    vec![
        s(10, SessionKind::Main, "", 0),
        s(11, SessionKind::Group, "Семейный чат и планы", 2),
        s(12, SessionKind::SlackThread, "#general · release plan", 0),
    ]
}

pub fn avatars() -> Vec<(u32, Avatar)> {
    vec![
        (
            1,
            Avatar::Generated {
                shape: AvatarShape::ALL[0],
                color: AvatarColor::Blue,
            },
        ),
        (
            3,
            Avatar::Generated {
                shape: AvatarShape::ALL[7],
                color: AvatarColor::Blue,
            },
        ),
        (
            4,
            Avatar::Generated {
                shape: AvatarShape::ALL[12],
                color: AvatarColor::Blue,
            },
        ),
        (
            5,
            Avatar::Generated {
                shape: AvatarShape::ALL[19],
                color: AvatarColor::Blue,
            },
        ),
    ]
}

pub fn chat_rows() -> Vec<ChatRow> {
    let r = |id, kind, text: &str| ChatRow {
        id,
        kind,
        text: text.into(),
        pending: false,
    };
    vec![
        r(1, RowKind::Notice, "Вчера 21:32"),
        r(2, RowKind::User, "Привет! Что умеет станция?"),
        r(
            3,
            RowKind::Bot,
            "Станция — это **настольный терминал** для ботов. Она умеет:\n\n- слушать и распознавать речь;\n- звонить боту голосом;\n- запускать команды, например `ls -la /apps`.",
        ),
        r(4, RowKind::Call, "Voice chat · 2 min"),
        r(5, RowKind::User, "Сделай заставку с часами и погодой, пожалуйста"),
        r(6, RowKind::Notice, "Сегодня 4:11"),
        r(7, RowKind::File, "clock.wasm\n12 KB"),
        r(8, RowKind::Bot, "Готово: залил новую заставку. Нажмите «Домой», чтобы посмотреть."),
        r(9, RowKind::User, "Поставь будильник на семь утра"),
    ]
}

/// A chat with long messages in the middle and at the end: paragraphs, lists, a code block
/// taller than a page, a long URL and a long word, Russian and English.
pub fn long_chat_rows() -> Vec<ChatRow> {
    let r = |id, kind, text: &str| ChatRow {
        id,
        kind,
        text: text.into(),
        pending: false,
    };
    vec![
        r(1, RowKind::Notice, "Сегодня 9:15"),
        r(
            2,
            RowKind::User,
            "Расскажи подробно, как устроена станция, с примерами",
        ),
        r(3, RowKind::Bot, LONG_MIDDLE),
        r(4, RowKind::User, "А как обновить прошивку?"),
        r(5, RowKind::Bot, LONG_LAST),
    ]
}

pub const LONG_MIDDLE: &str = "Станция — это **настольный терминал** для ботов: она слушает, \
говорит, показывает переписку и запускает маленькие приложения. Внутри два ядра, одно занято \
звуком, другое экраном и сетью.\n\nЧто она умеет:\n\n- слушать и распознавать речь, даже \
когда бот сам говорит;\n- звонить боту голосом и показывать субтитры;\n- запускать команды, \
например `ls -la /apps`, и показывать их вывод;\n- хранить последние тридцать два сообщения \
каждого чата.\n\nПример сборки:\n\n```\n$ cargo build --release\n   Compiling ui v0.1.0\n   \
Compiling ui-paper v0.1.0\n   Compiling station v0.1.0\n    Finished release in 42.1s\n$ \
ls target/release\nstation\nstation.bin\nstation.elf\n$ espflash flash station.elf\n\
Connecting...\nChip: esp32s3\nFlash: 8MB\nWriting 1.2MB...\nDone.\n```\n\nПодробнее в \
https://example.com/microstation/docs/epaper-ux.md#47-messages-and-chat-reading-pages-cut-between-lines \
и в файле Превысокомногорассмотрительствующий_длинный_идентификатор_без_пробелов_вообще.txt.";

pub const LONG_LAST: &str = "Обновление идёт само: станция раз в сутки спрашивает сервер, \
есть ли новая версия, и если есть, скачивает её во второй раздел, проверяет подпись и \
перезапускается. Если новая версия не запустилась, станция сама возвращается к старой.\n\n\
Шаги вручную:\n\n1. Откройте «Настройки», затем «Обновления».\n2. Нажмите «Проверить \
сейчас» и дождитесь конца загрузки, это может занять минуту.\n3. Нажмите «Перезапустить».\n\n\
The update is signed; an unsigned image is refused and the old one keeps running. \
Last line: the end of the very last message.";

pub fn settings() -> SettingsModel {
    SettingsModel {
        volume: 60,
        brightness: 0,
        permission: PermissionMode::Ask,
        wifi_ssid: Some("ExampleNet-5G".into()),
        account: Some("alexandra.sample@example.com".into()),
        version: "1.4.0".into(),
        ip: Some("192.168.1.57".into()),
        free_ram_kb: 112,
        free_psram_kb: 3654,
        psram_kb: 4096,
        storage: "1.2 / 8 MB".into(),
    }
}

pub fn update(state: UpdateState) -> UpdateModel {
    UpdateModel {
        version: "1.4.0".into(),
        board: "Waveshare ESP32-S3-ePaper-1.54 V2".into(),
        slot: "ota_0".into(),
        mode: UpdateMode::Ask,
        candidates: false,
        state,
        reinstall: true,
    }
}

/// A signed-in station with its lists loaded.
pub fn base() -> Paper {
    let mut p = Paper::new();
    p.apply(Model::Status(status()));
    p.apply(Model::WakeListening(true));
    p.apply(Model::Bots(Listing::Items(bots())));
    for (bot, avatar) in avatars() {
        p.apply(Model::BotAvatar { bot, avatar });
    }
    p.data.sessions_for = Some(1);
    p.apply(Model::Sessions(Listing::Items(sessions())));
    p.data.sessions_for = None;
    p.apply(Model::Settings(settings()));
    p.apply(Model::UtcOffset(180));
    p.apply(Model::WakeWord(Some(WakeSettings {
        enabled: true,
        sensitivity: WakeSensitivity::Default,
        action: WakeAction::Call,
    })));
    p.apply(Model::Skill(SkillState::Installed {
        update_available: false,
    }));
    p.apply(Model::Update(Some(update(UpdateState::UpToDate))));
    p
}

fn open_chat(p: &mut Paper) {
    p.apply(Model::Chat(ChatUpdate::Open {
        bot: 1,
        session: 10,
        title: "Грок".into(),
        rows: chat_rows(),
        more_older: true,
    }));
}

fn call(p: &mut Paper, phase: CallPhase, minutes: u16, caption: Option<&str>) {
    p.data.call = Some(Call {
        name: "Грок".into(),
        minutes,
        ..Call::default()
    });
    p.apply(Model::Call(CallModel {
        phase,
        muted: false,
    }));
    if let Some(t) = caption {
        p.apply(Model::Caption(Caption {
            who: Speaker::Bot,
            text: t.into(),
        }));
    }
    p.screen = Screen::Call;
}

const CAPTION: &str = "Завтра в Москве облачно, около минус трёх, к вечеру снег. Возьмите зонт или капюшон, и не забудьте перчатки: ветер северный, до восьми метров в секунду.";
const HEARD: &str = "Какая погода будет завтра утром в Москве?";
const REPLY: &str = "Завтра утром в Москве около **−3 °C**, облачно, к вечеру снег. Ветер северный, до 8 м/с: возьмите перчатки.";
const REPLY_LONG: &str = "Завтра утром в Москве около **−3 °C**, облачно. Днём до −1 °C, к вечеру снег, на дорогах гололёд. Ветер северный, до 8 м/с: возьмите перчатки и шарф. В выходные потеплеет до +2 °C, а в понедельник снова мороз.";

// ---------------------------------------------------------------------------------------------
// Scenes
// ---------------------------------------------------------------------------------------------

pub struct Scene {
    pub name: &'static str,
    /// Caption on the contact sheet (what it shows; the LED where it matters).
    pub caption: &'static str,
    pub build: fn() -> Paper,
}

macro_rules! scenes {
    ($( $name:literal, $cap:literal => $body:expr; )*) => {
        pub static SCENES: &[Scene] = &[ $( Scene { name: $name, caption: $cap, build: $body }, )* ];
    };
}

scenes! {
    "boot", "Boot: starting" => || Paper::new();
    "buttons", "First run: the buttons card" => || {
        let mut p = Paper::new();
        p.apply(Model::Status(Status { wifi: WifiLevel::Off, ..status() }));
        p.screen = Screen::Buttons;
        p
    };
    "wifi_scanning", "Wi-Fi: scanning" => || {
        let mut p = Paper::new();
        p.apply(Model::Status(Status { wifi: WifiLevel::Off, cloud: CloudState::Offline, ..status() }));
        p.apply(Model::Wifi(WifiModel::Scanning));
        p.screen = Screen::Wifi { focus: 0, sonic: false };
        p
    };
    "wifi_list", "Wi-Fi: networks, last row Scan again" => || {
        let mut p = base();
        p.apply(Model::Wifi(WifiModel::Networks(networks())));
        p.screen = Screen::Wifi { focus: 1, sonic: false };
        p
    };
    "wifi_saved", "Wi-Fi: a saved network" => || {
        let mut p = base();
        p.screen = Screen::Ask { ask: Ask::SavedNetwork("ExampleNet".into()), focus: 1 };
        p
    };
    "wifi_sonic", "Wi-Fi: password by sound, listening" => || {
        let mut p = base();
        p.apply(Model::Sonic(SonicModel::Invite { url: SONIC_URL.into(), qr: None }));
        p.screen = Screen::Wifi { focus: 1, sonic: true };
        p
    };
    "wifi_sonic_receiving", "Wi-Fi: password by sound, receiving" => || {
        let mut p = base();
        p.apply(Model::Sonic(SonicModel::Invite { url: SONIC_URL.into(), qr: None }));
        p.apply(Model::Sonic(SonicModel::Phase(SonicPhase::Receiving(43))));
        p.screen = Screen::Wifi { focus: 1, sonic: true };
        p
    };
    "wifi_connecting", "Wi-Fi: connecting" => || {
        let mut p = base();
        p.apply(Model::Wifi(WifiModel::Connecting { ssid: "Домашняя сеть Ивановых на втором этаже".into() }));
        p.screen = Screen::Wifi { focus: 0, sonic: false };
        p
    };
    "wifi_failed", "Wi-Fi: could not connect" => || {
        let mut p = base();
        p.apply(Model::Wifi(WifiModel::Failed {
            ssid: "Домашняя сеть Ивановых".into(),
            reason: WifiFail::WrongPassword,
        }));
        p.screen = Screen::Wifi { focus: 1, sonic: false };
        p
    };
    "wifi_connected", "Wi-Fi: connected (1.5 s)" => || {
        let mut p = base();
        p.apply(Model::Wifi(WifiModel::Connected { ssid: "ExampleNet-5G".into() }));
        p.screen = Screen::Wifi { focus: 0, sonic: false };
        p
    };
    "signin_qr", "Sign-in: QR page (3 px modules)" => || {
        let mut p = base();
        p.apply(Model::SignIn(SignInModel::Code {
            url: LOGIN_URL.into(),
            code: "482 915".into(),
            expires_in_s: 230,
            qr: None,
        }));
        p.screen = Screen::SignIn { code_page: false };
        p
    };
    "signin_code", "Sign-in: code page" => || {
        let mut p = base();
        p.apply(Model::SignIn(SignInModel::Code {
            url: LOGIN_URL.into(),
            code: "482 915".into(),
            expires_in_s: 230,
            qr: None,
        }));
        p.screen = Screen::SignIn { code_page: true };
        p
    };
    "signin_expired", "Sign-in: code expired" => || {
        let mut p = base();
        p.apply(Model::SignIn(SignInModel::Failed(SignInFail::Expired)));
        p.screen = Screen::SignIn { code_page: true };
        p
    };
    "skill_offer", "Setup: skill offer" => || {
        let mut p = base();
        p.apply(Model::Skill(SkillState::NotInstalled));
        p.screen = Screen::Skill { focus: 0 };
        p
    };
    "home", "Home: Call Grok focused; ear = Hey Grok on" => || {
        let mut p = base();
        p.screen = Screen::Home { focus: 0 };
        p
    };
    "home_messages", "Home: Messages focused" => || {
        let mut p = base();
        p.screen = Screen::Home { focus: 2 };
        p
    };
    "home_app", "Home: a home app's strip" => || {
        let mut p = base();
        p.apply(Model::Home(HomeModel {
            app: Some(HomeApp { name: "Clock & weather".into(), fullscreen: false }),
            unread: 0,
        }));
        p.screen = Screen::Home { focus: 0 };
        p
    };
    "home_offline", "Home: offline mark, no ear, on USB" => || {
        let mut p = base();
        p.apply(Model::Status(Status { cloud: CloudState::Offline, battery: None, wifi: WifiLevel::Bars(1), ..status() }));
        p.apply(Model::WakeListening(false));
        p.screen = Screen::Home { focus: 0 };
        p
    };
    "home_remote", "Home: the bot works on the station (title)" => || {
        let mut p = base();
        p.apply(Model::Remote(RemoteActivity::Exec("ls -la /apps/clock".into())));
        p.screen = Screen::Home { focus: 0 };
        p
    };
    "chats", "Chats: bots and threads; select calls" => || {
        let mut p = base();
        p.screen = Screen::Chats { focus: 0 };
        p
    };
    "chats_thread", "Chats: a thread focused" => || {
        let mut p = base();
        p.screen = Screen::Chats { focus: 2 };
        p
    };
    "chats_page2", "Chats: page 2" => || {
        let mut p = base();
        p.screen = Screen::Chats { focus: 6 };
        p
    };
    "chats_offline", "Chats: could not load" => || {
        let mut p = base();
        p.apply(Model::Bots(Listing::Failed(LoadFail::Offline)));
        p.screen = Screen::Chats { focus: 0 };
        p
    };
    "messages", "Messages: select opens the chat" => || {
        let mut p = base();
        p.screen = Screen::Messages { focus: 2 };
        p
    };
    "chat", "Chat: newest page, bot typing" => || {
        let mut p = base();
        open_chat(&mut p);
        p.apply(Model::Chat(ChatUpdate::Activity(BotActivity::Typing)));
        p.screen = Screen::Chat { page: 0 };
        p
    };
    "chat_older", "Chat: an older page, ↓new in the title" => || {
        let mut p = base();
        open_chat(&mut p);
        p.data.chat.unseen = true;
        p.screen = Screen::Chat { page: 1 };
        p
    };
    "chat_oldest", "Chat: the oldest page" => || {
        let mut p = base();
        open_chat(&mut p);
        p.screen = Screen::Chat { page: 9 };
        p
    };
    "chat_long_code", "Chat: a code block taller than a page goes on over pages" => || {
        let mut p = base();
        p.apply(Model::Chat(ChatUpdate::Open {
            bot: 1,
            session: 10,
            title: "Грок".into(),
            rows: long_chat_rows(),
            more_older: false,
        }));
        p.screen = Screen::Chat { page: 7 };
        p
    };
    "call_connecting", "Call: connecting" => || {
        let mut p = base();
        call(&mut p, CallPhase::Connecting, 0, None);
        p
    };
    "call_listening", "Call: listening, your turn" => || {
        let mut p = base();
        call(&mut p, CallPhase::Listening, 1, None);
        p
    };
    "call_thinking", "Call: thinking" => || {
        let mut p = base();
        call(&mut p, CallPhase::Thinking, 2, None);
        p
    };
    "call_speaking", "Call: bot speaking, caption (≤ 1 / 3 s)" => || {
        let mut p = base();
        call(&mut p, CallPhase::Speaking, 2, Some(CAPTION));
        p
    };
    "call_interrupted", "Call: interrupted; LED blinked once" => || {
        let mut p = base();
        call(&mut p, CallPhase::Speaking, 2, Some("Завтра в Москве облачно, около минус трёх, к вечеру снег. Возьмите зонт"));
        p.apply(Model::CallCut);
        p.apply(Model::Call(CallModel { phase: CallPhase::Listening, muted: false }));
        p
    };
    "call_ended", "Call: ended (3 s)" => || {
        let mut p = base();
        call(&mut p, CallPhase::Ended(CallEnd::ByBot), 4, None);
        p
    };
    "talk_recording", "Push-to-talk: BOOT held; LED lit" => || {
        let mut p = base();
        p.data.talk = Some(Talk::Recording);
        p.screen = Screen::Talk;
        p
    };
    "talk_recognising", "Push-to-talk: recognising" => || {
        let mut p = base();
        p.data.talk = Some(Talk::Recognising);
        p.screen = Screen::Talk;
        p
    };
    "talk_thinking", "Push-to-talk: sent, thinking" => || {
        let mut p = base();
        p.data.talk = Some(Talk::Thinking { heard: HEARD.into() });
        p.screen = Screen::Talk;
        p
    };
    "talk_answering", "Push-to-talk: answer spoken" => || {
        let mut p = base();
        p.data.talk = Some(Talk::Answering { heard: HEARD.into(), reply: REPLY.into() });
        p.screen = Screen::Talk;
        p
    };
    "talk_answered_long", "Push-to-talk: answered, long reply" => || {
        let mut p = base();
        p.data.talk = Some(Talk::Answered { heard: HEARD.into(), reply: REPLY_LONG.into() });
        p.screen = Screen::Talk;
        p
    };
    "talk_failed", "Push-to-talk: didn't catch that (3 s)" => || {
        let mut p = base();
        p.data.talk = Some(Talk::Failed(TalkFail::NoSpeech));
        p.screen = Screen::Talk;
        p
    };
    "wake_call", "Hey Grok: calling; LED blink + chime" => || {
        let mut p = base();
        p.apply(Model::WakeCall(Some(WakeCall { bot: 1, name: "Грок".into(), seconds: 0, kind: WakeAction::Call })));
        p.screen = Screen::Home { focus: 0 };
        p
    };
    "wake_message", "Hey Grok: message" => || {
        let mut p = base();
        p.apply(Model::WakeCall(Some(WakeCall { bot: 1, name: "Грок".into(), seconds: 0, kind: WakeAction::Message })));
        p.screen = Screen::Chats { focus: 0 };
        p
    };
    "settings", "Settings: page 1" => || {
        let mut p = base();
        p.screen = Screen::Settings { focus: 0 };
        p
    };
    "settings_page2", "Settings: page 2" => || {
        let mut p = base();
        p.screen = Screen::Settings { focus: 7 };
        p
    };
    "settings_page3", "Settings: page 3, with an app" => || {
        let mut p = base();
        p.apply(Model::App(Some(AppModel { name: "Snake".into(), fullscreen: false })));
        p.screen = Screen::Settings { focus: 14 };
        p
    };
    "settings_volume", "Settings: volume" => || {
        let mut p = base();
        p.screen = Screen::Volume;
        p
    };
    "settings_timezone", "Settings: time zone" => || {
        let mut p = base();
        p.screen = Screen::TimeZone { focus: 17 };
        p
    };
    "settings_about", "About: downloading" => || {
        let mut p = base();
        p.apply(Model::Update(Some(update(UpdateState::Downloading { version: "1.5.0".into(), percent: 43 }))));
        p.screen = Screen::About { focus: 2 };
        p
    };
    "settings_about_ready", "About: ready to restart" => || {
        let mut p = base();
        p.apply(Model::Update(Some(update(UpdateState::Ready { version: "1.5.0".into() }))));
        p.screen = Screen::About { focus: 3 };
        p
    };
    "settings_about_page2", "About: page 2" => || {
        let mut p = base();
        p.screen = Screen::About { focus: 5 };
        p
    };
    "settings_about_candidates", "About: a release candidate, candidates on" => || {
        let mut p = base();
        p.apply(Model::Update(Some(UpdateModel {
            version: "1.5.0-rc.2".into(),
            candidates: true,
            ..update(UpdateState::UpToDate)
        })));
        p.screen = Screen::About { focus: 4 };
        p
    };
    "settings_skill", "Settings: bot skill" => || {
        let mut p = base();
        p.apply(Model::Skill(SkillState::Installed { update_available: true }));
        p.screen = Screen::SkillPage { focus: 0 };
        p
    };
    "settings_account", "Settings: account" => || {
        let mut p = base();
        p.screen = Screen::Account { focus: 0 };
        p
    };
    "settings_allow_always", "Bot access → Always: asks first" => || {
        let mut p = base();
        p.screen = Screen::Ask { ask: Ask::AllowAlways, focus: 0 };
        p
    };
    "settings_signout", "Account → Sign out" => || {
        let mut p = base();
        p.screen = Screen::Ask { ask: Ask::SignOut, focus: 0 };
        p
    };
    "settings_app", "Settings → App" => || {
        let mut p = base();
        p.apply(Model::App(Some(AppModel { name: "Snake".into(), fullscreen: false })));
        p.screen = Screen::Ask { ask: Ask::App, focus: 0 };
        p
    };
    "permission", "Backend dialog: permission" => || {
        let mut p = base();
        p.apply(Model::Permission(Some(PermissionRequest {
            id: 7,
            kind: PermissionKind::Exec,
            detail: "curl -s https://wttr.in/Moscow?format=3 > /tmp/w.txt".into(),
        })));
        p.screen = Screen::Home { focus: 0 };
        p
    };
    "update_restart", "Update: restart now?" => || {
        let mut p = base();
        p.apply(Model::UpdateAsk(Some(UpdateQuestion::Restart { version: "1.5.0".into() })));
        p.dialog_focus = 0;
        p
    };
    "update_install", "Update: install from the bot?" => || {
        let mut p = base();
        p.apply(Model::UpdateAsk(Some(UpdateQuestion::Install {
            version: "1.3.2".into(),
            running: "1.4.0".into(),
            older: true,
        })));
        p
    };
    "update_notice", "Update: notice" => || {
        let mut p = base();
        p.apply(Model::UpdateAsk(Some(UpdateQuestion::Notice(
            "Update 1.5.0 did not start properly. Still on 1.4.0.".into(),
        ))));
        p
    };
    "app", "App: windowed; keys are its clicks" => || {
        let mut p = base();
        p.apply(Model::App(Some(AppModel { name: "Snake".into(), fullscreen: false })));
        p.screen = Screen::App;
        p
    };
    "app_fullscreen", "App: fullscreen" => || {
        let mut p = base();
        p.apply(Model::App(Some(AppModel { name: "Snake".into(), fullscreen: true })));
        p.screen = Screen::App;
        p
    };
    "toast_saved", "Toast in the hint bar (4 s)" => || {
        let mut p = base();
        p.apply(Model::Toast(ToastKind::Ok, "Saved".into()));
        p.screen = Screen::Settings { focus: 3 };
        p
    };
    "toast_talk_short", "Toast: push-to-talk too short" => || {
        let mut p = base();
        p.apply(Model::Toast(ToastKind::Info, "Hold BOOT as you speak".into()));
        p.screen = Screen::Home { focus: 0 };
        p
    };
    "toast_offline", "Toast: offline, nothing recorded" => || {
        let mut p = base();
        p.apply(Model::Status(Status { cloud: CloudState::Offline, ..status() }));
        p.apply(Model::Toast(ToastKind::Error, "Offline".into()));
        p.screen = Screen::Home { focus: 0 };
        p
    };
}

/// Render a scene: the frontend's frame, then a sample app where an app owns pixels.
pub fn render(scene: &Scene) -> Fb {
    render_on(scene, Glass::SQUARE)
}

/// Render a scene on `glass`.
pub fn render_on(scene: &Scene, glass: Glass) -> Fb {
    let p = (scene.build)().into_glass(glass);
    let mut fb = Fb::new(glass.w as usize, glass.h as usize);
    p.render(&mut fb).unwrap();
    if let Some(r) = p.app_area() {
        sample_app(&mut fb, r, p.data.home.app.is_some());
    }
    fb
}

/// The text lines a scene draws.
pub fn texts(scene: &Scene) -> Vec<TextRun> {
    let p = (scene.build)();
    let mut t = Texts::default();
    p.draw(&mut t);
    t.0
}

/// What an app might draw: a clock-and-weather strip, or a game.
fn sample_app(fb: &mut Fb, r: Rect, strip: bool) {
    use uikit::text::{label, Align};
    let mut t = Target::new(fb);
    let mut c = Canvas::new(&mut t, r, &PAPER);
    let (ink, paper) = (color::BLACK, color::WHITE);
    c.fill(r, paper);
    if strip {
        label(
            &mut c,
            Rect::new(r.x + 6, r.y, 90, r.h),
            "−3 °C",
            &font::TITLE,
            ink,
            paper,
            Align::Left,
        );
        label(
            &mut c,
            Rect::new(r.x + 96, r.y + 2, 98, 18),
            "Москва",
            &font::SMALL,
            ink,
            paper,
            Align::Right,
        );
        label(
            &mut c,
            Rect::new(r.x + 96, r.y + 19, 98, 18),
            "снег к вечеру",
            &font::SMALL,
            ink,
            paper,
            Align::Right,
        );
        return;
    }
    // Snake: a frame, a snake of squares, an apple, a score.
    let field = Rect::new(r.x + 8, r.y + 22, r.w - 16, r.h - 30);
    c.round_frame(field, 0, 2, ink, paper);
    label(
        &mut c,
        Rect::new(r.x + 8, r.y + 2, r.w - 16, 18),
        "Score 12",
        &font::SMALL,
        ink,
        paper,
        Align::Left,
    );
    let cells = [
        (5, 6),
        (6, 6),
        (7, 6),
        (8, 6),
        (8, 5),
        (8, 4),
        (9, 4),
        (10, 4),
    ];
    for (x, y) in cells {
        c.fill(
            Rect::new(field.x + 4 + x * 10, field.y + 4 + y * 10, 9, 9),
            ink,
        );
    }
    c.disc(field.x + 4 + 14 * 10, field.y + 4 + 9 * 10, 9, ink, paper);
}
