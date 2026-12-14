//! Screen flash: the phone's own screen as a soft light for its front camera in the dark. The
//! screen shows a picture of the chosen colour at full brightness; turning the flash off puts
//! the phone's brightness, automatic brightness, screen timeout and rotation back as they were.
//! Plugcam has no app on the phone, so the picture opens in the phone's own image viewer.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::adb::Adb;

/// Colour temperatures offered, in kelvin: warm, neutral, daylight, cool.
pub const KELVINS: [u32; 4] = [3000, 4500, 6500, 8000];
pub const DEFAULT_KELVIN: u32 = 6500;
/// Light strengths offered, in percent of full brightness: less light also costs the phone less
/// power, which matters on a USB port that gives less than the screen and camera together use.
pub const LEVELS: [u32; 3] = [50, 75, 100];
pub const DEFAULT_LEVEL: u32 = 100;

/// The top of Android's brightness setting in manual mode.
const MAX_BRIGHTNESS: u32 = 255;
/// While the viewer opens with its bars and its zoom-in, so the light comes on full screen.
const DIM_BRIGHTNESS: u32 = 1;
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
    pub auto_rotate: String,
    pub rotation: String,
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
    let out = phone.shell(
        "input keyevent KEYCODE_WAKEUP; \
         dumpsys window | grep -E 'isKeyguardShowing|mShowingLockscreen|mDreamingLockscreen'; echo ==; \
         settings get system screen_brightness_mode; settings get system screen_brightness; \
         settings get system screen_off_timeout; settings get system accelerometer_rotation; \
         settings get system user_rotation",
    )?;
    let (window, values) = out.split_once("==").ok_or_else(|| format!("unexpected reply: {out:?}"))?;
    if ["isKeyguardShowing=true", "mShowingLockscreen=true", "mDreamingLockscreen=true"].iter().any(|s| window.contains(s)) {
        return Err(FlashError::Locked);
    }
    // Written back into a shell command later, so only numbers (or `null`, an unset value).
    let values: Vec<&str> = values.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let valid = |v: &&str| *v == "null" || (!v.is_empty() && v.bytes().all(|b| b.is_ascii_digit() || b == b'-'));
    match values[..] {
        [mode, brightness, timeout, auto_rotate, rotation] if values.iter().all(valid) => Ok(Saved {
            serial: serial.to_string(),
            brightness_mode: mode.to_string(),
            brightness: brightness.to_string(),
            screen_off_timeout: timeout.to_string(),
            auto_rotate: auto_rotate.to_string(),
            rotation: rotation.to_string(),
        }),
        _ => Err(FlashError::Failed(format!("unexpected settings: {values:?}"))),
    }
}

/// The colour on the screen at `level` percent brightness, with no automatic brightness or
/// timeout and the screen held upright. Returns the viewer it opened, if a known one.
pub fn light(phone: &dyn Phone, kelvin: u32, level: u32) -> Result<Option<String>, String> {
    // Upright: the viewer would otherwise turn with a phone standing on its side and show the
    // picture, shaped for the upright screen, as a strip in the middle.
    let out = phone.shell(&format!(
        "settings put system accelerometer_rotation 0 && settings put system user_rotation 0 \
         && settings put system screen_brightness_mode 0 && settings put system screen_brightness {DIM_BRIGHTNESS} \
         && settings put system screen_off_timeout {STAY_ON_MS} && {SCREEN_AND_VIEWERS}"
    ))?;
    open(phone, kelvin, level, &out)
}

/// Shows the colour of `kelvin` instead of the one on screen.
pub fn show(phone: &dyn Phone, kelvin: u32, level: u32) -> Result<Option<String>, String> {
    let out = phone.shell(&format!("settings put system screen_brightness {DIM_BRIGHTNESS}; {SCREEN_AND_VIEWERS}"))?;
    open(phone, kelvin, level, &out)
}

/// A new light strength while lit.
pub fn set_level(phone: &dyn Phone, level: u32) -> Result<(), String> {
    phone.shell(&format!("settings put system screen_brightness {}", brightness(level))).map(drop)
}

/// Android's brightness setting for `level` percent.
fn brightness(level: u32) -> u32 {
    (MAX_BRIGHTNESS * level.min(100)).div_ceil(100).max(DIM_BRIGHTNESS)
}

/// Deletes the old picture and prints what `open` needs: the screen size and the viewers.
const SCREEN_AND_VIEWERS: &str = "rm -f /sdcard/Download/plugcam-flash-*.jpg; wm size; pm list packages";

/// Opens a picture of the colour of `kelvin` that fills the upright screen, then turns the
/// brightness up to `level` percent.
fn open(phone: &dyn Phone, kelvin: u32, level: u32, screen_and_viewers: &str) -> Result<Option<String>, String> {
    let screen = screen_size(screen_and_viewers).ok_or("unknown screen size")?;
    let (width, height) = picture_size(screen);
    let rgb = kelvin_rgb(kelvin);
    let pixels: Vec<u8> = (0..width * height).flat_map(|_| rgb).collect();
    let mut jpeg = Vec::new();
    jpeg_encoder::Encoder::new(&mut jpeg, 95)
        .encode(&pixels, width as u16, height as u16, jpeg_encoder::ColorType::Rgb)
        .map_err(|e| e.to_string())?;

    let path = format!("{DIR}/plugcam-flash-{kelvin}.jpg");
    phone.push(&jpeg, &path)?;
    let installed = |v: &str| screen_and_viewers.lines().any(|l| l.trim() == format!("package:{v}"));
    let viewer = VIEWERS.into_iter().find(|v| installed(v));
    let only = viewer.map(|v| format!(" -p {v}")).unwrap_or_default();
    let started = phone.shell(&format!("am start -W -a android.intent.action.VIEW -t image/jpeg -d file://{path}{only}"))?;
    if started.contains("Error") {
        return Err(started.trim().to_string());
    }
    let full = format!("settings put system screen_brightness {}", brightness(level));
    if viewer.is_some() {
        // The viewer shows its bars at first; a tap on the picture hides them, which takes a
        // moment to animate.
        std::thread::sleep(Duration::from_millis(400));
        phone.shell(&format!("input tap {} {} && sleep 0.4 && {full}", screen.0 / 2, screen.1 / 2))?;
    } else {
        phone.shell(&full)?;
    }
    Ok(viewer.map(String::from))
}

/// Closes the viewer the flash opened, if it is still in front, and deletes the picture.
pub fn close(phone: &dyn Phone, viewer: Option<&str>) -> Result<(), String> {
    let back = viewer.map_or(String::new(), |v| {
        format!("dumpsys activity activities | grep -E 'mResumedActivity|topResumedActivity' | grep -q ' {v}/' && input keyevent KEYCODE_BACK; ")
    });
    phone.shell(&format!("{back}rm -f {DIR}/plugcam-flash-*.jpg")).map(drop)
}

/// Puts back what `prepare` read, automatic brightness last: when it was on, it takes over the
/// brightness again.
pub fn restore(phone: &dyn Phone, saved: &Saved) -> Result<(), String> {
    let command = [
        ("screen_brightness", &saved.brightness),
        ("screen_off_timeout", &saved.screen_off_timeout),
        ("user_rotation", &saved.rotation),
        ("accelerometer_rotation", &saved.auto_rotate),
        ("screen_brightness_mode", &saved.brightness_mode),
    ]
    .map(|(key, value)| match value.as_str() {
        "null" => format!("settings delete system {key}"),
        value => format!("settings put system {key} {value}"),
    })
    .join(" && ");
    phone.shell(&command).map(drop)
}

/// The upright screen from `wm size`: the override, when set, is what apps get.
fn screen_size(output: &str) -> Option<(u32, u32)> {
    let size = |prefix: &str| {
        let line = output.lines().find_map(|l| l.trim().strip_prefix(prefix))?;
        let (w, h) = line.trim().split_once('x')?;
        Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?))
    };
    size("Override size:").or_else(|| size("Physical size:")).filter(|&(w, h)| w > 0 && h > 0)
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
    fn the_picture_has_the_upright_screens_shape() {
        assert_eq!(screen_size("Physical size: 1440x3040\nOverride size: 720x1520\npackage:x"), Some((720, 1520)));
        assert_eq!(screen_size("Physical size: 1080x2400"), Some((1080, 2400)));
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
            let reply = self.replies.iter().find(|(part, _)| command.contains(part)).map_or("", |(_, r)| r);
            Ok(reply.to_string())
        }
        fn push(&self, data: &[u8], remote: &str) -> Result<(), String> {
            self.pushed.borrow_mut().push((data.len(), remote.to_string()));
            Ok(())
        }
    }

    const WOKEN: &str = "KEYCODE_WAKEUP";
    const UNLOCKED_ADAPTIVE: &str =
        "    mShowingDream=false mDreamingLockscreen=false\n    isKeyguardShowing=false\n==\n1\n97\n120000\n1\n0\n";
    const SCREEN: &str = "Physical size: 1440x3040\nOverride size: 720x1520\npackage:com.android.chrome\npackage:com.sec.android.gallery3d\n";

    fn saved() -> Saved {
        Saved {
            serial: "RF8".into(),
            brightness_mode: "1".into(),
            brightness: "97".into(),
            screen_off_timeout: "120000".into(),
            auto_rotate: "1".into(),
            rotation: "0".into(),
        }
    }

    #[test]
    fn prepare_wakes_the_phone_reads_the_settings_and_changes_nothing() {
        let phone = Fake::new(&[(WOKEN, UNLOCKED_ADAPTIVE)]);
        assert_eq!(prepare(&phone, "RF8").unwrap(), saved());
        assert_eq!(phone.commands().len(), 1);
        assert!(phone.commands()[0].starts_with("input keyevent KEYCODE_WAKEUP;"));
        assert!(!phone.commands()[0].contains("settings put"));
    }

    #[test]
    fn a_locked_phone_or_strange_settings_are_refused() {
        for window in ["isKeyguardShowing=true", "mShowingDream=false mDreamingLockscreen=true", "mShowingLockscreen=true"] {
            let reply: &'static str = Box::leak(format!("{window}\n==\n1\n97\n120000\n1\n0\n").into_boxed_str());
            assert_eq!(prepare(&Fake::new(&[(WOKEN, reply)]), "RF8"), Err(FlashError::Locked), "{window}");
        }
        for odd in ["==\n1\n97\n120000\n1\n", "==\n1\n97; reboot\n120000\n1\n0", "==\n1\n97\n120000\n1\n0\n5", "no marker"] {
            let phone = Fake::new(&[(WOKEN, odd)]);
            assert!(matches!(prepare(&phone, "RF8"), Err(FlashError::Failed(_))), "{odd:?}");
        }
        let unset = Fake::new(&[(WOKEN, "==\nnull\n128\n-1\n1\n0\n")]);
        assert_eq!(prepare(&unset, "RF8").unwrap().brightness_mode, "null");
    }

    #[test]
    fn light_opens_the_colour_dim_and_turns_it_to_full_once_the_bars_are_gone() {
        let phone = Fake::new(&[("wm size", SCREEN), ("am start", "Status: ok\n")]);
        assert_eq!(light(&phone, 3000, 100).unwrap().as_deref(), Some("com.sec.android.gallery3d"));
        let commands = phone.commands();
        assert_eq!(
            commands[0],
            format!(
                "settings put system accelerometer_rotation 0 && settings put system user_rotation 0 \
                 && settings put system screen_brightness_mode 0 && settings put system screen_brightness 1 \
                 && settings put system screen_off_timeout 86400000 && {SCREEN_AND_VIEWERS}"
            )
        );
        assert_eq!(
            commands[1],
            "am start -W -a android.intent.action.VIEW -t image/jpeg -d file:///sdcard/Download/plugcam-flash-3000.jpg -p com.sec.android.gallery3d"
        );
        assert_eq!(commands[2], "input tap 360 760 && sleep 0.4 && settings put system screen_brightness 255");
        assert_eq!(commands.len(), 3);
        let pushed = phone.pushed.borrow();
        assert_eq!(pushed[0].1, "/sdcard/Download/plugcam-flash-3000.jpg");
        assert!(pushed[0].0 > 100);
    }

    #[test]
    fn without_a_known_viewer_any_viewer_opens_it_and_nothing_is_tapped() {
        let phone = Fake::new(&[("wm size", "Physical size: 1080x2400\npackage:org.example\n")]);
        assert_eq!(show(&phone, 6500, 75), Ok(None));
        let commands = phone.commands();
        assert_eq!(commands[0], format!("settings put system screen_brightness 1; {SCREEN_AND_VIEWERS}"));
        assert!(commands[1].ends_with("plugcam-flash-6500.jpg"));
        assert_eq!(commands[2], "settings put system screen_brightness 192");
        assert_eq!(commands.len(), 3);
        let failing = Fake::new(&[("wm size", "Physical size: 1080x2400"), ("am start", "Error: Activity not started")]);
        assert!(show(&failing, 6500, 100).is_err());
    }

    #[test]
    fn levels_are_shares_of_full_brightness() {
        assert_eq!(LEVELS.map(brightness), [128, 192, 255]);
        assert_eq!(brightness(0), 1);
        assert_eq!(brightness(500), 255);
        let phone = Fake::new(&[]);
        set_level(&phone, 50).unwrap();
        assert_eq!(phone.commands(), ["settings put system screen_brightness 128"]);
    }

    #[test]
    fn restore_puts_each_value_back_and_automatic_brightness_last() {
        let phone = Fake::new(&[]);
        restore(&phone, &saved()).unwrap();
        assert_eq!(
            phone.commands(),
            ["settings put system screen_brightness 97 && settings put system screen_off_timeout 120000 \
              && settings put system user_rotation 0 && settings put system accelerometer_rotation 1 \
              && settings put system screen_brightness_mode 1"]
        );
        let phone = Fake::new(&[]);
        restore(&phone, &Saved { brightness_mode: "null".into(), ..saved() }).unwrap();
        assert!(phone.commands()[0].ends_with("&& settings delete system screen_brightness_mode"));
    }

    #[test]
    fn close_backs_out_of_the_viewer_only_while_it_is_in_front() {
        let phone = Fake::new(&[]);
        close(&phone, Some("com.sec.android.gallery3d")).unwrap();
        assert_eq!(
            phone.commands(),
            ["dumpsys activity activities | grep -E 'mResumedActivity|topResumedActivity' | grep -q ' com.sec.android.gallery3d/' \
              && input keyevent KEYCODE_BACK; rm -f /sdcard/Download/plugcam-flash-*.jpg"]
        );
        let phone = Fake::new(&[]);
        close(&phone, None).unwrap();
        assert_eq!(phone.commands(), ["rm -f /sdcard/Download/plugcam-flash-*.jpg"]);
    }
}
