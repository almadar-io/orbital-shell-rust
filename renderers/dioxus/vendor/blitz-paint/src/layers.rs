use anyrender::PaintScene;
use kurbo::{Affine, Shape};
use peniko::Mix;
use std::cell::Cell;

const LAYER_LIMIT: usize = 1024;

thread_local! {
    // A document is painted on one thread; two painted at once must not count each other's layers.
    static LAYERS_USED: Cell<usize> = const { Cell::new(0) };
}

pub(crate) fn reset_layer_stats() {
    LAYERS_USED.set(0);
}

pub(crate) fn maybe_with_layer<S: PaintScene, F: FnOnce(&mut S)>(
    scene: &mut S,
    condition: bool,
    opacity: f32,
    transform: Affine,
    shape: &impl Shape,
    paint_layer: F,
) {
    let layer_used = maybe_push_layer(scene, condition, opacity, transform, shape);
    paint_layer(scene);
    maybe_pop_layer(scene, layer_used);
}

pub(crate) fn maybe_push_layer(
    scene: &mut impl PaintScene,
    condition: bool,
    opacity: f32,
    transform: Affine,
    shape: &impl Shape,
) -> bool {
    if !condition {
        return false;
    }
    // Check if clips are above limit
    let layers_available = LAYERS_USED.get() <= LAYER_LIMIT;
    if !layers_available {
        return false;
    }
    let blend_mode = if opacity == 1.0 {
        #[allow(deprecated)]
        Mix::Clip
    } else {
        Mix::Normal
    };

    // Actually push the clip layer
    scene.push_layer(blend_mode, opacity, transform, shape);

    // Update accounting
    LAYERS_USED.set(LAYERS_USED.get() + 1);

    true
}

pub(crate) fn maybe_pop_layer(scene: &mut impl PaintScene, condition: bool) {
    if condition {
        scene.pop_layer();
    }
}
