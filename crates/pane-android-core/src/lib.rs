//! Native half of the Android app: hardware video decoding straight onto a `Surface`, and the JNI
//! bridge between `io.github.akhan157.pane.Native` and [`pane_client::Client`].

#[cfg(any(target_os = "android", test))]
mod audio;
#[cfg(target_os = "android")]
mod codec;
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
mod decoder;
#[cfg(target_os = "android")]
mod jni_bridge;
#[cfg(target_os = "android")]
mod log;
