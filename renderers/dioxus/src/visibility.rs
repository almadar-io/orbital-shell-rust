use dioxus::prelude::*;
use dioxus_core::use_hook_with_cleanup;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Snapshot {
    pub rect: Option<[f32; 4]>,
    pub viewport: [f32; 2],
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            rect: None,
            viewport: [0.0, 0.0],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Intersection {
    pub visible: bool,
    pub element_fraction: f32,
    pub viewport_height_fraction: f32,
}

pub fn intersection(snapshot: Snapshot, margin: [f32; 4]) -> Intersection {
    let Some([x, y, width, height]) = snapshot.rect else {
        return Intersection {
            visible: false,
            element_fraction: 0.0,
            viewport_height_fraction: 0.0,
        };
    };
    let [viewport_width, viewport_height] = snapshot.viewport;
    let left = x.max(-margin[3]);
    let top = y.max(-margin[0]);
    let right = (x + width).min(viewport_width + margin[1]);
    let bottom = (y + height).min(viewport_height + margin[2]);
    let overlap_width = (right - left).max(0.0);
    let overlap_height = (bottom - top).max(0.0);
    let overlap = overlap_width * overlap_height;
    Intersection {
        visible: overlap > 0.0,
        element_fraction: if width > 0.0 && height > 0.0 {
            overlap / (width * height)
        } else {
            0.0
        },
        viewport_height_fraction: if viewport_height > 0.0 {
            overlap_height / viewport_height
        } else {
            0.0
        },
    }
}

pub fn root_margin(input: &str, viewport: [f32; 2]) -> Option<[f32; 4]> {
    let values = input.split_whitespace().collect::<Vec<_>>();
    if values.is_empty() || values.len() > 4 {
        return None;
    }
    let expanded = match values.as_slice() {
        [a] => [*a, *a, *a, *a],
        [a, b] => [*a, *b, *a, *b],
        [a, b, c] => [*a, *b, *c, *b],
        [a, b, c, d] => [*a, *b, *c, *d],
        _ => return None,
    };
    let mut margins = [0.0; 4];
    for (index, value) in expanded.into_iter().enumerate() {
        let reference = if index % 2 == 0 {
            viewport[1]
        } else {
            viewport[0]
        };
        margins[index] = if let Some(px) = value.strip_suffix("px") {
            px.parse::<f32>().ok()?
        } else if let Some(percent) = value.strip_suffix('%') {
            percent.parse::<f32>().ok()? * reference / 100.0
        } else {
            return None;
        };
    }
    Some(margins)
}

static NEXT_ID: AtomicUsize = AtomicUsize::new(1);
thread_local! {
    static OBSERVERS: RefCell<HashMap<usize, Signal<Snapshot>>> = RefCell::new(HashMap::new());
}

pub fn use_visibility() -> (usize, Signal<Snapshot>) {
    let snapshot = use_signal(Snapshot::default);
    let id = use_hook_with_cleanup(
        move || {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            OBSERVERS.with(|observers| {
                observers.borrow_mut().insert(id, snapshot);
            });
            id
        },
        move |id| {
            OBSERVERS.with(|observers| {
                observers.borrow_mut().remove(&id);
            });
        },
    );
    (id, snapshot)
}

/// The box standing for an observed element that paints several: the first one near the viewport, else the first.
fn representative(boxes: impl Iterator<Item = [f32; 4]>, viewport: [f32; 2]) -> Option<[f32; 4]> {
    let mut first = None;
    for rect in boxes {
        let snapshot = Snapshot { rect: Some(rect), viewport };
        if intersection(snapshot, NEAR_VIEWPORT).visible {
            return Some(rect);
        }
        first.get_or_insert(rect);
    }
    first
}

/// What a wrapper's last layout says of its trait's output: `None` before the first measurement or while it paints no
/// box (absent), else whether any box is near the viewport.
pub fn presence_of(snapshot: Snapshot) -> Option<bool> {
    if snapshot.viewport == [0.0, 0.0] || snapshot.rect.is_none() {
        return None;
    }
    Some(intersection(snapshot, NEAR_VIEWPORT).visible)
}

/// The boxes each trait paints, by wrapper id.
pub type PresenceBoxes = HashMap<String, HashMap<usize, bool>>;

/// Record wrapper `id` of `source` as `visible` (`None`: it paints nothing now) and answer what `ClientCore::report_presence`
/// takes: every box painted now, by its trait.
pub fn note_presence<'a>(boxes: &'a mut PresenceBoxes, source: &str, id: usize, visible: Option<bool>) -> Vec<(&'a str, bool)> {
    let own = boxes.entry(source.to_string()).or_default();
    match visible {
        Some(visible) => {
            own.insert(id, visible);
        }
        None => {
            own.remove(&id);
        }
    }
    if own.is_empty() {
        boxes.remove(source);
    }
    boxes.iter().flat_map(|(name, own)| own.values().map(move |visible| (name.as_str(), *visible))).collect()
}

/// The web's presence margin (`traitPresence.ts`): output within 200px of the viewport counts as on screen.
pub const NEAR_VIEWPORT: [f32; 4] = [200.0; 4];

pub fn sync_layout(window: &dioxus_native::Window, positions: &[(usize, [f32; 4])]) {
    let size = window.inner_size();
    let viewport = [size.width as f32, size.height as f32];
    let observers = OBSERVERS.with(|observers| {
        observers
            .borrow()
            .iter()
            .map(|(&id, &signal)| (id, signal))
            .collect::<Vec<_>>()
    });
    for (id, mut signal) in observers {
        let rect = representative(
            positions.iter().filter(|(node_id, _)| *node_id == id).map(|(_, bounds)| *bounds),
            viewport,
        );
        let next = Snapshot { rect, viewport };
        if *signal.peek() != next {
            signal.set(next);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intersection_uses_element_and_viewport_fractions() {
        let snapshot = Snapshot {
            rect: Some([0.0, 70.0, 100.0, 100.0]),
            viewport: [100.0, 100.0],
        };
        let hit = intersection(snapshot, [0.0; 4]);
        assert!(hit.visible);
        assert_eq!(hit.element_fraction, 0.3);
        assert_eq!(hit.viewport_height_fraction, 0.3);
        assert!(
            !intersection(
                Snapshot {
                    rect: Some([0.0, 101.0, 100.0, 10.0]),
                    viewport: [100.0, 100.0]
                },
                [0.0; 4]
            )
            .visible
        );
    }

    #[test]
    fn a_wrapper_is_unmeasured_or_absent_until_it_paints_a_box() {
        let measured = |rect| Snapshot { rect, viewport: [100.0, 100.0] };
        assert_eq!(presence_of(Snapshot::default()), None);
        assert_eq!(presence_of(measured(None)), None);
        assert_eq!(presence_of(measured(Some([0.0, 0.0, 10.0, 10.0]))), Some(true));
        assert_eq!(presence_of(measured(Some([0.0, 900.0, 10.0, 10.0]))), Some(false));
    }

    #[test]
    fn every_painted_wrapper_is_reported_and_gone_when_it_paints_nothing() {
        let mut boxes = PresenceBoxes::new();
        assert_eq!(note_presence(&mut boxes, "T", 1, Some(false)), vec![("T", false)]);
        let mut both = note_presence(&mut boxes, "T", 2, Some(true));
        both.sort_unstable();
        assert_eq!(both, vec![("T", false), ("T", true)]);
        note_presence(&mut boxes, "T", 2, None);
        assert!(note_presence(&mut boxes, "T", 1, None).is_empty());
    }

    #[test]
    fn a_wrapper_painting_several_boxes_is_represented_by_the_one_near_the_viewport() {
        let far = [0.0, 5000.0, 100.0, 100.0];
        let near = [0.0, 50.0, 100.0, 100.0];
        assert_eq!(representative([far, near].into_iter(), [100.0, 100.0]), Some(near));
        assert_eq!(representative([far].into_iter(), [100.0, 100.0]), Some(far));
        assert_eq!(representative(std::iter::empty(), [100.0, 100.0]), None);
    }

    #[test]
    fn root_margin_expands_all_four_edges() {
        assert_eq!(
            root_margin("10px 20%", [100.0, 200.0]),
            Some([10.0, 20.0, 10.0, 20.0])
        );
        assert_eq!(root_margin("bad", [100.0, 200.0]), None);
    }
}
