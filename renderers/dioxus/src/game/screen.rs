//! The phone's screen as the mounted canvas declares it: `orientation` and `systemBars`. The shell looks the
//! declaration up and hands it to the platform; a canvas that declares neither asks for nothing.

use std::sync::Mutex;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Orientation {
    #[default]
    Any,
    Portrait,
    Landscape,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Screen {
    orientation: Orientation,
    bars_hidden: bool,
}

impl Screen {
    pub(super) fn of(node: &serde_json::Value) -> Option<Self> {
        let fields = node.get("props").unwrap_or(node);
        let text = |key| fields.get(key).and_then(serde_json::Value::as_str);
        let (orientation, bars) = (text("orientation"), text("systemBars"));
        if orientation.is_none() && bars.is_none() {
            return None;
        }
        let orientation = match orientation {
            Some("landscape") => Orientation::Landscape,
            Some("portrait") => Orientation::Portrait,
            _ => Orientation::Any,
        };
        Some(Self { orientation, bars_hidden: bars == Some("hidden") })
    }
}

/// The declaring canvases on screen, in mount order.
#[derive(Default)]
struct Declared(Vec<(u64, Screen)>);

impl Declared {
    fn declare(&mut self, canvas: u64, screen: Option<Screen>) {
        match (self.0.iter().position(|(id, _)| *id == canvas), screen) {
            (Some(at), Some(screen)) => self.0[at].1 = screen,
            (Some(at), None) => {
                self.0.remove(at);
            }
            (None, Some(screen)) => self.0.push((canvas, screen)),
            (None, None) => {}
        }
    }

    /// What the newest declaring canvas asks for.
    #[cfg(any(test, target_os = "android"))]
    fn wanted(&self) -> Screen {
        self.0.last().map(|(_, screen)| *screen).unwrap_or_default()
    }
}

static DECLARED: Mutex<Declared> = Mutex::new(Declared(Vec::new()));

pub(super) fn declare(canvas: u64, screen: Option<Screen>) {
    DECLARED.lock().expect("screen declarations poisoned").declare(canvas, screen);
}

/// Hand the platform what the page wants, once per change. Runs once a frame, so a page that replaces another
/// (one canvas gone, the next mounted) turns the phone once.
#[cfg(target_os = "android")]
pub(crate) fn sync() {
    static APPLIED: Mutex<Option<Screen>> = Mutex::new(None);
    let wanted = DECLARED.lock().expect("screen declarations poisoned").wanted();
    let mut applied = APPLIED.lock().expect("applied screen poisoned");
    if applied.replace(wanted) != Some(wanted) {
        if let Err(error) = platform::apply(wanted) {
            tracing::warn!(target: super::NS, %error, ?wanted, "the screen the page declares was not applied");
        }
    }
}

#[cfg(target_os = "android")]
mod platform {
    use super::{Orientation, Screen};
    use crate::java_class::JavaClass;

    static CLASS: JavaClass = JavaClass::new();

    pub(super) fn apply(screen: Screen) -> Result<(), String> {
        let orientation = match screen.orientation {
            Orientation::Any => "any",
            Orientation::Portrait => "portrait",
            Orientation::Landscape => "landscape",
        };
        CLASS.with(|env, class| {
            let orientation = env.new_string(orientation)?;
            env.call_static_method(class, "apply", "(Ljava/lang/String;Z)V", &[(&orientation).into(), screen.bars_hidden.into()])?;
            Ok(())
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_com_google_androidgamesdk_OrbitalScreen_nativeInstall(
        env: jni::JNIEnv<'_>,
        class: jni::objects::JClass<'_>,
    ) {
        CLASS.install(env, class);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SIDEWAYS: Screen = Screen { orientation: Orientation::Landscape, bars_hidden: true };

    #[test]
    fn a_canvas_states_its_orientation_and_bars_and_one_that_does_not_asks_for_nothing() {
        let declared = json!({ "type": "canvas", "orientation": "landscape", "systemBars": "hidden" });
        assert_eq!(Screen::of(&declared), Some(SIDEWAYS));
        assert_eq!(Screen::of(&json!({ "type": "canvas", "props": declared })), Some(SIDEWAYS));
        assert_eq!(Screen::of(&json!({ "orientation": "any", "systemBars": "shown" })), Some(Screen::default()));
        assert_eq!(Screen::of(&json!({ "type": "canvas", "mode": "2d" })), None, "control");
    }

    #[test]
    fn the_screen_follows_the_newest_declaring_canvas_and_goes_back_when_it_leaves() {
        let mut declared = Declared::default();
        assert_eq!(declared.wanted(), Screen::default(), "control: nothing is mounted");
        declared.declare(1, Some(SIDEWAYS));
        declared.declare(2, None);
        assert_eq!(declared.wanted(), SIDEWAYS, "a canvas that declares nothing changes nothing");
        declared.declare(3, Some(Screen::default()));
        assert_eq!(declared.wanted(), Screen::default());
        declared.declare(3, None);
        assert_eq!(declared.wanted(), SIDEWAYS);
        declared.declare(1, None);
        assert_eq!(declared.wanted(), Screen::default());
    }
}
