//! Screen flash: the phone's own screen as a soft light for its front camera in the dark. The
//! screen shows a picture of the chosen colour at full brightness; turning the flash off puts
//! the phone's brightness, its automatic brightness and its screen timeout back as they were.
//! Plugcam has no app on the phone, so the picture opens in the phone's own image viewer.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::adb::Adb;

/// Colour temperatures offered, in kelvin: warm, neutral, daylight, cool.
pub const KELVINS: [u32; 4] = [3000, 4500, 6500, 8000];
pub const DEFAULT_KELVIN: u32 = 6500;

/// The top of Android's brightness setting in manual mode.
const MAX_BRIGHTNESS: u32 = 255;
/// Screen timeout while lit (a day): the light must not go out in the middle of a call.
const STAY_ON_MS: u32 = 86_400_000;
const DIR: &str = "/sdcard/Download";
/// Image viewers known to open a `file://` picture and to hide their bars on a tap, best first.
const VIEWERS: [&str; 5] = [
    "com.sec.android.gallery3d",
    "com.google.android.apps.photos",
    "com.miui.gallery",
    "com.coloros.gallery3d",
    "com.oneplus.gallery",
];

/// The colour of a black body at `kelvin`, as sRGB (Tanner Helland's fit of the CIE 1964 data,
/// good from 1000 K to 40000 K).
pub fn kelvin_rgb(kelvin: u32) -> [u8; 3] {
    let t = f64::from(kelvin.clamp(1000, 40000)) / 100.0;
    let red = if t <= 66.0 { 255.0 } else { 329.698_727_446 * (t - 60.0).powf(-0.133_204_759_2) };
    let green = if t <= 66.0 {
        99.470_802_586_1 * t.ln() - 161.119_568_166_1
    } else {
        288.122_169_528_3 * (t - 60.0).powf(-0.075_514_849_2)
    };
    let blue = if t >= 66.0 {
        255.0
    } else if t <= 19.0 {
        0.0
    } else {
        138.517_731_223_1 * (t - 10.0).ln() - 305.044_792_730_7
    };
    [red, green, blue].map(|c| c.round().clamp(0.0, 255.0) as u8)
}

/// The phone settings the flash changes, as `settings get` printed them, to put back exactly.
/// Kept in the settings file until they are back, so a cable pulled or a crash while lit is
/// undone the next time that phone is ready.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Saved {
    pub serial: String,
    pub brightness_mode: String,
    pub brightness: String,
    pub screen_off_timeout: String,
}

/// Why the light did not come on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlashError {
    /// The lock screen would cover the picture.
    Locked,
    Failed(String),
}

impl From<String> for FlashError {
    fn from(e: String) -> Self {
        Self::Failed(e)
    }
}

/// What the flash needs from a phone.
pub trait Phone {
    fn shell(&self, command: &str) -> Result<String, String>;
    fn push(&self, data: &[u8], remote: &str) -> Result<(), String>;
}

/// A phone over adb.
pub struct AdbPhone<'a> {
    pub adb: &'a Adb,
    pub serial: &'a str,
}

impl Phone for AdbPhone<'_> {
    fn shell(&self, command: &str) -> Result<String, String> {
        self.adb.shell(self.serial, command).map_err(|e| e.to_string())
    }

    fn push(&self, data: &[u8], remote: &str) -> Result<(), String> {
        let name = remote.rsplit('/').next().unwrap_or("plugcam-flash");
        let local = std::env::temp_dir().join(format!("{}-{name}", std::process::id()));
        std::fs::write(&local, data).map_err(|e| e.to_string())?;
        let pushed = self.adb.push(self.serial, &local, remote).map_err(|e| e.to_string());
        let _ = std::fs::remove_file(&local);
        pushed
    }
}

/// Wakes the screen and reads what `light` will change. Nothing is changed yet.
pub fn prepare(phone: &dyn Phone, serial: &str) -> Result<Saved, FlashError> {
    phone.shell("input keyevent KEYCODE_WAKEUP")?;
    let window = phone.shell("dumpsys window | grep -E 'isKeyguardShowing|mShowingLockscreen|mDreamingLockscreen'; true")?;
    if window.contains("isKeyguardShowing=true")
        || window.contains("mShowingLockscreen=true")
        || window.contains("mDreamingLockscreen=true")
    {
        return Err(FlashError::Locked);
    }
    let values = phone.shell(
        "settings get system screen_brightness_mode; settings get system screen_brightness; \
         settings get system screen_off_timeout",
    )?;
    // Written back into a shell command later, so only numbers (or `null`, an unset value).
    let values: Vec<&str> = values.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let valid = |v: &str| v == "null" || (!v.is_empty() && v.bytes().all(|b| b.is_ascii_digit() || b == b'-'));
    match values[..] {
        [mode, brightness, timeout] if [mode, brightness, timeout].into_iter().all(valid) => Ok(Saved {
            serial: serial.to_string(),
            brightness_mode: mode.to_string(),
            brightness: brightness.to_string(),
            screen_off_timeout: timeout.to_string(),
        }),
        _ => Err(FlashError::Failed(format!("unexpected settings: {values:?}"))),
    }
}

/// Full brightness, no automatic brightness or timeout, and the colour on screen. Returns the
/// viewer it opened, if a known one.
pub fn light(phone: &dyn Phone, kelvin: u32) -> Result<Option<String>, String> {
    phone.shell(&format!(
        "settings put system screen_brightness_mode 0 && settings put system screen_brightness {MAX_BRIGHTNESS} \
         && settings put system screen_off_timeout {STAY_ON_MS}"
    ))?;
    show(phone, kelvin)
}

/// Opens a picture of the colour of `kelvin` that fills the screen.
pub fn show(phone: &dyn Phone, kelvin: u32) -> Result<Option<String>, String> {
    let screen = screen_size(&phone.shell("wm size; dumpsys input | grep -m1 SurfaceOrientation")?)
        .ok_or("unknown screen size")?;
    let (width, height) = picture_size(screen);
    let rgb = kelvin_rgb(kelvin);
    let pixels: Vec<u8> = (0..width * height).flat_map(|_| rgb).collect();
    let mut jpeg = Vec::new();
    jpeg_encoder::Encoder::new(&mut jpeg, 95)
        .encode(&pixels, width as u16, height as u16, jpeg_encoder::ColorType::Rgb)
        .map_err(|e| e.to_string())?;

    let path = format!("{DIR}/plugcam-flash-{kelvin}.jpg");
    phone.shell(&format!("rm -f {DIR}/plugcam-flash-*.jpg"))?;
    phone.push(&jpeg, &path)?;
    let packages = phone.shell("pm list packages")?;
    let viewer = VIEWERS.into_iter().find(|v| packages.lines().any(|l| l.trim() == format!("package:{v}")));
    let only = viewer.map(|v| format!(" -p {v}")).unwrap_or_default();
    let started = phone.shell(&format!("am start -W -a android.intent.action.VIEW -t image/jpeg -d file://{path}{only}"))?;
    if started.contains("Error") {
        return Err(started.trim().to_string());
    }
    if viewer.is_some() {
        // The viewer shows its bars at first; a tap on the picture hides them.
        std::thread::sleep(Duration::from_millis(800));
        phone.shell(&format!("input tap {} {}", screen.0 / 2, screen.1 / 2))?;
    }
    Ok(viewer.map(String::from))
}

/// Closes the viewer the flash opened, if it is still in front, and deletes the picture.
pub fn close(phone: &dyn Phone, viewer: Option<&str>) -> Result<(), String> {
    if let Some(viewer) = viewer {
        let top = phone.shell("dumpsys activity activities | grep -E 'mResumedActivity|topResumedActivity'; true")?;
        if top.contains(&format!(" {viewer}/")) {
            phone.shell("input keyevent KEYCODE_BACK")?;
        }
    }
    phone.shell(&format!("rm -f {DIR}/plugcam-flash-*.jpg")).map(drop)
}

/// Puts back what `prepare` read: brightness, then timeout, then automatic brightness, which
/// takes over the brightness again when it was on.
pub fn restore(phone: &dyn Phone, saved: &Saved) -> Result<(), String> {
    let command = [
        ("screen_brightness", &saved.brightness),
        ("screen_off_timeout", &saved.screen_off_timeout),
        ("screen_brightness_mode", &saved.brightness_mode),
    ]
    .map(|(key, value)| match value.as_str() {
        "null" => format!("settings delete system {key}"),
        value => format!("settings put system {key} {value}"),
    })
    .join(" && ");
    phone.shell(&command).map(drop)
}

/// The screen as it is turned now, from `wm size` (the override, when set, is what apps get)
/// and the input orientation (1 and 3 are landscape).
fn screen_size(output: &str) -> Option<(u32, u32)> {
    let size = |prefix: &str| {
        let line = output.lines().find_map(|l| l.trim().strip_prefix(prefix))?;
        let (w, h) = line.trim().split_once('x')?;
        Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?))
    };
    let (w, h) = size("Override size:").or_else(|| size("Physical size:")).filter(|&(w, h)| w > 0 && h > 0)?;
    let landscape = output
        .lines()
        .find_map(|l| l.trim().strip_prefix("SurfaceOrientation:"))
        .is_some_and(|o| matches!(o.trim(), "1" | "3"));
    Some(if landscape == (w < h) { (h, w) } else { (w, h) })
}

/// The screen's exact shape at about 400 pixels on the short side: the viewer fits the picture
/// to the screen, so any other shape would leave bars, and a solid colour needs no detail.
fn picture_size((width, height): (u32, u32)) -> (u32, u32) {
    let gcd = |mut a: u32, mut b: u32| {
        while b != 0 {
            (a, b) = (b, a % b);
        }
        a
    };
    let g = gcd(width, height);
    let (w, h) = (width / g, height / g);
    let scale = (400 / w.min(h)).max(1);
    if w * scale > width { (width, height) } else { (w * scale, h * scale) }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    #[test]
    fn kelvin_gives_the_black_body_colour() {
        let near = |a: [u8; 3], b: [u8; 3]| a.iter().zip(b).all(|(&x, y)| x.abs_diff(y) <= 1);
        for (kelvin, rgb) in [(3000, [255, 177, 110]), (4500, [255, 218, 187]), (6500, [255, 254, 250]), (8000, [221, 230, 255])] {
            assert!(near(kelvin_rgb(kelvin), rgb), "{kelvin} K: {:?}", kelvin_rgb(kelvin));
        }
        // Warmer is redder, cooler is bluer, all the way.
        let colours: Vec<_> = (10..=120).map(|k| kelvin_rgb(k * 100)).collect();
        assert!(colours.windows(2).all(|w| w[0][2] <= w[1][2] && w[0][0] >= w[1][0]));
        assert_eq!(kelvin_rgb(0), kelvin_rgb(1000));
        assert_eq!(kelvin_rgb(u32::MAX), kelvin_rgb(40000));
    }

    #[test]
    fn the_picture_has_the_screens_shape_in_either_orientation() {
        let portrait = "Physical size: 1440x3040\nOverride size: 720x1520\n      SurfaceOrientation: 0\n";
        assert_eq!(screen_size(portrait), Some((720, 1520)));
        assert_eq!(screen_size(&portrait.replace(": 0", ": 1")), Some((1520, 720)));
        assert_eq!(screen_size("Physical size: 1080x2400\nSurfaceOrientation: 3"), Some((2400, 1080)));
        assert_eq!(screen_size("Physical size: 2400x1080\nSurfaceOrientation: 0"), Some((1080, 2400)));
        assert_eq!(screen_size("garbage"), None);

        assert_eq!(picture_size((720, 1520)), (396, 836));
        assert_eq!(picture_size((1080, 2400)), (396, 880));
        assert_eq!(picture_size((1520, 720)), (836, 396));
        // No common shape smaller than the screen: the screen size itself.
        assert_eq!(picture_size((1081, 2401)), (1081, 2401));
        for size in [(720, 1520), (1080, 2400), (1440, 3200), (1081, 2401)] {
            let (w, h) = picture_size(size);
            assert_eq!(u64::from(w) * u64::from(size.1), u64::from(h) * u64::from(size.0), "{size:?}");
        }
    }

    /// A phone that answers from a script and records what it was asked.
    struct Fake {
        replies: Vec<(&'static str, &'static str)>,
        log: RefCell<Vec<String>>,
        pushed: RefCell<Vec<(usize, String)>>,
    }

    impl Fake {
        fn new(replies: &[(&'static str, &'static str)]) -> Self {
            Self { replies: replies.to_vec(), log: RefCell::default(), pushed: RefCell::default() }
        }
        fn commands(&self) -> Vec<String> {
            self.log.borrow().clone()
        }
    }

    impl Phone for Fake {
        fn shell(&self, command: &str) -> Result<String, String> {
            self.log.borrow_mut().push(command.to_string());
            let reply = self.replies.iter().find(|(start, _)| command.starts_with(start)).map_or("", |(_, r)| r);
            Ok(reply.to_string())
        }
        fn push(&self, data: &[u8], remote: &str) -> Result<(), String> {
            self.pushed.borrow_mut().push((data.len(), remote.to_string()));
            Ok(())
        }
    }

    const UNLOCKED: (&str, &str) = ("dumpsys window", "    mShowingDream=false mDreamingLockscreen=false\n    isKeyguardShowing=false\n");
    const ADAPTIVE: (&str, &str) = ("settings get", "1\n97\n120000\n");

    #[test]
    fn prepare_reads_the_settings_and_changes_nothing() {
        let phone = Fake::new(&[UNLOCKED, ADAPTIVE]);
        let saved = prepare(&phone, "RF8").unwrap();
        assert_eq!(
            saved,
            Saved { serial: "RF8".into(), brightness_mode: "1".into(), brightness: "97".into(), screen_off_timeout: "120000".into() }
        );
        assert!(phone.commands().iter().all(|c| !c.contains("settings put")));
    }

    #[test]
    fn a_locked_phone_or_strange_settings_are_refused() {
        let locked = Fake::new(&[("dumpsys window", "isKeyguardShowing=true"), ADAPTIVE]);
        assert_eq!(prepare(&locked, "RF8"), Err(FlashError::Locked));
        let dreaming = Fake::new(&[("dumpsys window", "mShowingDream=false mDreamingLockscreen=true"), ADAPTIVE]);
        assert_eq!(prepare(&dreaming, "RF8"), Err(FlashError::Locked));
        for odd in ["1\n97\n", "1\n97; reboot\n120000", "1\n97\n120000\n5"] {
            let phone = Fake::new(&[UNLOCKED, ("settings get", odd)]);
            assert!(matches!(prepare(&phone, "RF8"), Err(FlashError::Failed(_))), "{odd:?}");
        }
        let unset = Fake::new(&[UNLOCKED, ("settings get", "null\n128\n-1\n")]);
        assert_eq!(prepare(&unset, "RF8").unwrap().brightness_mode, "null");
    }

    #[test]
    fn light_turns_automatic_brightness_off_goes_to_full_and_shows_the_colour() {
        let phone = Fake::new(&[
            ("wm size", "Physical size: 1440x3040\nOverride size: 720x1520\nSurfaceOrientation: 0"),
            ("pm list packages", "package:com.android.chrome\npackage:com.sec.android.gallery3d\n"),
            ("am start", "Status: ok\n"),
        ]);
        assert_eq!(light(&phone, 3000).unwrap().as_deref(), Some("com.sec.android.gallery3d"));
        let commands = phone.commands();
        assert_eq!(
            commands[0],
            "settings put system screen_brightness_mode 0 && settings put system screen_brightness 255 \
             && settings put system screen_off_timeout 86400000"
        );
        assert!(commands.iter().any(|c| c
            == "am start -W -a android.intent.action.VIEW -t image/jpeg -d file:///sdcard/Download/plugcam-flash-3000.jpg -p com.sec.android.gallery3d"));
        assert_eq!(commands.last().unwrap(), "input tap 360 760");
        let pushed = phone.pushed.borrow();
        assert_eq!(pushed[0].1, "/sdcard/Download/plugcam-flash-3000.jpg");
        assert!(pushed[0].0 > 100);
    }

    #[test]
    fn without_a_known_viewer_any_viewer_opens_it_and_nothing_is_tapped() {
        let phone = Fake::new(&[("wm size", "Physical size: 1080x2400"), ("pm list packages", "package:org.example\n")]);
        assert_eq!(show(&phone, 6500), Ok(None));
        let commands = phone.commands();
        assert!(commands.iter().any(|c| c.ends_with("plugcam-flash-6500.jpg")));
        assert!(!commands.iter().any(|c| c.starts_with("input tap")));
        let failing = Fake::new(&[("wm size", "Physical size: 1080x2400"), ("am start", "Error: Activity not started")]);
        assert!(show(&failing, 6500).is_err());
    }

    #[test]
    fn restore_puts_each_value_back_and_automatic_brightness_last() {
        let phone = Fake::new(&[]);
        let saved = Saved { serial: "RF8".into(), brightness_mode: "1".into(), brightness: "97".into(), screen_off_timeout: "120000".into() };
        restore(&phone, &saved).unwrap();
        assert_eq!(
            phone.commands(),
            ["settings put system screen_brightness 97 && settings put system screen_off_timeout 120000 \
              && settings put system screen_brightness_mode 1"]
        );
        let phone = Fake::new(&[]);
        restore(&phone, &Saved { brightness_mode: "null".into(), ..saved }).unwrap();
        assert!(phone.commands()[0].ends_with("&& settings delete system screen_brightness_mode"));
    }

    #[test]
    fn close_backs_out_of_the_viewer_only_while_it_is_in_front() {
        let front = Fake::new(&[(
            "dumpsys activity",
            "    mResumedActivity: ActivityRecord{b6eb5d8 u0 com.sec.android.gallery3d/com.samsung.android.gallery.app.activity.external.GalleryExternalActivity t43}",
        )]);
        close(&front, Some("com.sec.android.gallery3d")).unwrap();
        assert_eq!(front.commands()[1], "input keyevent KEYCODE_BACK");
        let behind = Fake::new(&[("dumpsys activity", "    mResumedActivity: ActivityRecord{1 u0 com.android.chrome/.Main t9}")]);
        close(&behind, Some("com.sec.android.gallery3d")).unwrap();
        assert_eq!(behind.commands()[1], "rm -f /sdcard/Download/plugcam-flash-*.jpg");
    }
}
