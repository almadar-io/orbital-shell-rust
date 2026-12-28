use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use anyrender::WindowRenderer;

pub use anyrender_vello::{
    wgpu::{Features, Limits},
    CustomPaintSource, PaintSourceRegistry, VelloRendererOptions,
};

pub use anyrender_vello::VelloWindowRenderer as InnerRenderer;

pub fn use_wgpu<T: CustomPaintSource>(create_source: impl FnOnce() -> T) -> u64 {
    use dioxus_core::{consume_context, use_hook_with_cleanup};

    let (_registry, id) = use_hook_with_cleanup(
        || {
            let registry = consume_context::<PaintSourceRegistry>();
            let source = Box::new(create_source());
            let id = registry.register(source);
            (registry, id)
        },
        |(registry, id)| {
            registry.unregister(id);
        },
    );

    id
}

/// Told of the window's device when the window has one, before its first frame.
pub type DeviceHook = fn(&anyrender_vello::DeviceHandle);

static DEVICE_HOOK: std::sync::RwLock<Option<DeviceHook>> = std::sync::RwLock::new(None);

/// Install (or clear, with `None`) the device hook, replacing any previous one.
pub fn set_device_hook(hook: Option<DeviceHook>) {
    *DEVICE_HOOK.write().expect("device hook poisoned") = hook;
}

#[derive(Clone)]
pub struct DioxusNativeWindowRenderer {
    inner: Rc<RefCell<InnerRenderer>>,
}

impl Default for DioxusNativeWindowRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl DioxusNativeWindowRenderer {
    pub fn new() -> Self {
        let vello_renderer = InnerRenderer::new();
        Self::with_inner_renderer(vello_renderer)
    }

    pub fn with_features_and_limits(features: Option<Features>, limits: Option<Limits>) -> Self {
        let vello_renderer = InnerRenderer::with_options(VelloRendererOptions {
            features,
            limits,
            ..Default::default()
        });
        Self::with_inner_renderer(vello_renderer)
    }

    fn with_inner_renderer(vello_renderer: InnerRenderer) -> Self {
        Self {
            inner: Rc::new(RefCell::new(vello_renderer)),
        }
    }
}

impl DioxusNativeWindowRenderer {
    pub fn paint_source_registry(&self) -> PaintSourceRegistry {
        self.inner.borrow().paint_source_registry()
    }

    pub fn register_custom_paint_source(&self, source: Box<dyn CustomPaintSource>) -> u64 {
        self.inner.borrow_mut().register_custom_paint_source(source)
    }

    pub fn unregister_custom_paint_source(&self, id: u64) {
        self.inner.borrow_mut().unregister_custom_paint_source(id)
    }
}

impl WindowRenderer for DioxusNativeWindowRenderer {
    type ScenePainter<'a>
        = <InnerRenderer as WindowRenderer>::ScenePainter<'a>
    where
        Self: 'a;

    fn resume(&mut self, window: Arc<dyn anyrender::WindowHandle>, width: u32, height: u32) {
        self.inner.borrow_mut().resume(window, width, height);
        let hook = *DEVICE_HOOK.read().expect("device hook poisoned");
        if let (Some(hook), Some(device)) = (hook, self.inner.borrow().current_device_handle()) {
            hook(device);
        }
    }

    fn suspend(&mut self) {
        self.inner.borrow_mut().suspend()
    }

    fn is_active(&self) -> bool {
        self.inner.borrow().is_active()
    }

    fn set_size(&mut self, width: u32, height: u32) {
        self.inner.borrow_mut().set_size(width, height)
    }

    fn render<F: FnOnce(&mut Self::ScenePainter<'_>)>(&mut self, draw_fn: F) {
        self.inner.borrow_mut().render(draw_fn)
    }
}
