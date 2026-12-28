//! One Java class of the Android template that Rust calls: its `nativeInstall` hands the class over, because a native
//! thread cannot find an app's class by name.

use jni::objects::{GlobalRef, JClass};
use jni::{JNIEnv, JavaVM};
use std::sync::OnceLock;

pub(crate) struct JavaClass(OnceLock<(JavaVM, GlobalRef)>);

impl JavaClass {
    pub(crate) const fn new() -> Self {
        Self(OnceLock::new())
    }

    pub(crate) fn install(&self, env: JNIEnv<'_>, class: JClass<'_>) {
        match env.get_java_vm().and_then(|vm| env.new_global_ref(class).map(|reference| (vm, reference))) {
            Ok(value) => {
                let _ = self.0.set(value);
            }
            Err(error) => tracing::error!(%error, "a Java class was not installed"),
        }
    }

    pub(crate) fn with(&self, call: impl FnOnce(&mut JNIEnv<'_>, &GlobalRef) -> jni::errors::Result<()>) -> Result<(), String> {
        let (vm, class) = self.0.get().ok_or("the Java class is not installed")?;
        let mut env = vm.attach_current_thread().map_err(|e| e.to_string())?;
        call(&mut env, class).map_err(|e| e.to_string())
    }
}
