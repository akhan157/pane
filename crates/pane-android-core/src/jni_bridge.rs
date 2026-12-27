//! `io.github.akhan157.pane.Native`. All calls are cheap and may come from the main thread; events are
//! delivered on the runtime's worker threads.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
use jni::objects::{GlobalRef, JClass, JObject, JObjectArray, JStaticMethodID, JString, JValue};
use jni::signature::{Primitive, ReturnType};
use jni::sys::{JNI_ERR, JNI_VERSION_1_6, jboolean, jint, jintArray, jobjectArray, jvalue};
use jni::{JNIEnv, JavaVM};
use pane_client::{Client, ClientConfig, ClientEvent, EndReason, Events};
use pane_proto::{
    ControlMessage, DisplayPreference, InputPurpose, MouseButton, PairingUri, VideoCodec,
    parse_fingerprint_hex,
};
use pane_transport::Identity;
use tracing::warn;

use crate::audio::Speaker;
use crate::codec::{MediaCodec, Window};
use crate::decoder::Decoder;

struct Bridge {
    vm: JavaVM,
    class: GlobalRef,
    /// Called on every pointer move, hence looked up only once.
    on_cursor: JStaticMethodID,
    runtime: tokio::runtime::Runtime,
    decoder: Decoder<Window>,
    speaker: Speaker,
    session: Mutex<Option<Session>>,
    /// The image being fetched from the PC. A newer copy makes it pointless.
    fetching: Mutex<Option<tokio::task::AbortHandle>>,
}

struct Session {
    id: jint,
    client: Client,
}

static BRIDGE: OnceLock<Bridge> = OnceLock::new();

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[unsafe(no_mangle)]
pub extern "system" fn JNI_OnLoad(vm: JavaVM, _: *mut std::ffi::c_void) -> jint {
    crate::log::init();
    match init(vm) {
        Ok(bridge) => {
            let _ = BRIDGE.set(bridge);
            JNI_VERSION_1_6
        }
        Err(err) => {
            tracing::error!("Initialization failed: {err:#}");
            JNI_ERR
        }
    }
}

fn init(vm: JavaVM) -> Result<Bridge> {
    let (class, on_cursor) = {
        let mut env = vm.get_env()?;
        // Threads attached later cannot look up app classes by name.
        let class = env.find_class("io/github/akhan157/pane/Native")?;
        let on_cursor = env.get_static_method_id(&class, "onCursor", "(IIIIZ)V")?;
        (env.new_global_ref(class)?, on_cursor)
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("pane-net")
        .enable_all()
        .build()?;
    Ok(Bridge {
        vm,
        class,
        on_cursor,
        runtime,
        decoder: Decoder::spawn::<MediaCodec>(),
        speaker: Speaker::spawn()?,
        session: Mutex::new(None),
        fetching: Mutex::new(None),
    })
}

fn bridge() -> &'static Bridge {
    BRIDGE.get().expect("library is loaded")
}

/// Runs `f` if a session is active.
fn with_client(f: impl FnOnce(&Client)) {
    if let Some(session) = lock(&bridge().session).as_ref() {
        f(&session.client);
    }
}

/// Forwards events of one session to Java, tagged with its number.
struct JavaEvents(jint);

impl JavaEvents {
    fn call(
        &self,
        name: &str,
        sig: &str,
        args: impl FnOnce(&mut JNIEnv<'_>) -> jni::errors::Result<Vec<JArg>>,
    ) {
        let b = bridge();
        // Stays attached until the thread ends, so repeated calls are cheap.
        let Ok(mut env) = b.vm.attach_current_thread_as_daemon() else {
            return;
        };
        // Frees the arguments, which would otherwise pile up on a thread that never returns to Java.
        let result = env.with_local_frame(16, |env| -> jni::errors::Result<()> {
            let args = args(env)?;
            let mut values = vec![JValue::Int(self.0)];
            values.extend(args.iter().map(JArg::value));
            let class: &JClass<'_> = b.class.as_obj().into();
            env.call_static_method(class, name, sig, &values).map(drop)
        });
        if let Err(err) = result {
            warn!("{name}: {err}");
            let _ = env.exception_describe();
            let _ = env.exception_clear();
        }
    }
}

enum JArg {
    Int(jint),
    Bool(bool),
    Object(JObject<'static>),
}

impl JArg {
    fn value(&self) -> JValue<'_, '_> {
        match self {
            Self::Int(v) => JValue::Int(*v),
            Self::Bool(v) => JValue::Bool(u8::from(*v)),
            Self::Object(o) => JValue::Object(o),
        }
    }

    fn string(env: &mut JNIEnv<'_>, text: &str) -> jni::errors::Result<Self> {
        let string = env.new_string(text)?;
        // Safe within the local frame of `JavaEvents::call`, which outlives the arguments.
        Ok(Self::Object(unsafe {
            JObject::from_raw(string.into_raw())
        }))
    }
}

impl JavaEvents {
    /// The app copies the image into a file, which is ours from then on.
    fn image_file(&self, id: u32) -> Option<String> {
        let b = bridge();
        let mut env = b.vm.attach_current_thread_as_daemon().ok()?;
        let result = env.with_local_frame(16, |env| -> jni::errors::Result<Option<String>> {
            let class: &JClass<'_> = b.class.as_obj().into();
            let args = [JValue::Int(self.0), JValue::Int(id as jint)];
            let path = env
                .call_static_method(class, "onReadImage", "(II)Ljava/lang/String;", &args)?
                .l()?;
            if path.is_null() {
                return Ok(None);
            }
            let path = JString::from(path);
            Ok(Some(env.get_string(&path)?.into()))
        });
        result.unwrap_or_else(|err| {
            warn!("onReadImage: {err}");
            let _ = env.exception_clear();
            None
        })
    }
}

impl Events for JavaEvents {
    fn read_image(&self, id: u32) -> Option<Vec<u8>> {
        let path = self.image_file(id)?;
        let image = std::fs::read(&path).ok();
        let _ = std::fs::remove_file(path);
        image
    }

    fn on_event(&self, event: ClientEvent) {
        use JArg::{Bool, Int, Object};
        match event {
            ClientEvent::CursorMoved {
                norm_x,
                norm_y,
                shape_id,
                visible,
                ..
            } => {
                let b = bridge();
                let Ok(mut env) = b.vm.attach_current_thread_as_daemon() else {
                    return;
                };
                let args = [
                    jvalue { i: self.0 },
                    jvalue { i: norm_x.into() },
                    jvalue { i: norm_y.into() },
                    jvalue {
                        i: shape_id as jint,
                    },
                    jvalue { z: visible.into() },
                ];
                let class: &JClass<'_> = b.class.as_obj().into();
                // The signature was checked when the method was looked up.
                let result = unsafe {
                    env.call_static_method_unchecked(
                        class,
                        b.on_cursor,
                        ReturnType::Primitive(Primitive::Void),
                        &args,
                    )
                };
                if result.is_err() {
                    let _ = env.exception_clear();
                }
            }
            ClientEvent::CursorShape {
                shape_id,
                width,
                height,
                hotspot_x,
                hotspot_y,
                rgba,
                ..
            } => self.call("onCursorShape", "(IIIIII[B)V", |env| {
                let bytes = env.byte_array_from_slice(&rgba)?;
                Ok(vec![
                    Int(shape_id as jint),
                    Int(width.into()),
                    Int(height.into()),
                    Int(hotspot_x.into()),
                    Int(hotspot_y.into()),
                    Object(unsafe { JObject::from_raw(bytes.into_raw()) }),
                ])
            }),
            ClientEvent::AwaitingApproval { code } => {
                self.call("onAwaitingApproval", "(ILjava/lang/String;)V", |env| {
                    Ok(vec![JArg::string(env, &code)?])
                });
            }
            ClientEvent::Streaming(hello) => {
                // "name\twidth\theight" per line.
                let outputs: Vec<String> = hello
                    .outputs
                    .iter()
                    .map(|o| format!("{}\t{}\t{}", o.name, o.width, o.height))
                    .collect();
                self.call(
                    "onStreaming",
                    "(ILjava/lang/String;IIZLjava/lang/String;I)V",
                    |env| {
                        Ok(vec![
                            JArg::string(env, &hello.host_name)?,
                            Int(hello.coded_width as jint),
                            Int(hello.coded_height as jint),
                            Bool(hello.desktop_resumed),
                            JArg::string(env, &outputs.join("\n"))?,
                            // One bit for each `MODE_`.
                            Int(1
                                | jint::from(hello.offers.extra_screen) << 1
                                | jint::from(hello.offers.separate_desktop) << 2),
                        ])
                    },
                );
            }
            ClientEvent::Reconnecting => self.call("onReconnecting", "(I)V", |_| Ok(vec![])),
            ClientEvent::Ended { reason, message } => {
                let reason = match reason {
                    EndReason::Closed => 0,
                    EndReason::Unreachable => 1,
                    EndReason::WrongHost => 2,
                    EndReason::NotAuthorized => 3,
                    EndReason::VersionMismatch => 4,
                    EndReason::Replaced => 5,
                    EndReason::HostError => 6,
                    EndReason::Unconfirmed => 7,
                };
                self.call("onEnded", "(IILjava/lang/String;)V", |env| {
                    Ok(vec![Int(reason), JArg::string(env, &message)?])
                });
            }
            ClientEvent::Focus {
                generation,
                editable,
                purpose,
                notice,
                ..
            } => {
                let purpose = match purpose {
                    InputPurpose::Normal => 0,
                    InputPurpose::Url => 1,
                    InputPurpose::Email => 2,
                    InputPurpose::Password => 3,
                    InputPurpose::Number => 4,
                    InputPurpose::Terminal => 5,
                };
                self.call("onFocus", "(IIZILjava/lang/String;)V", |env| {
                    let notice = match &notice {
                        Some(text) => JArg::string(env, text)?,
                        None => Object(JObject::null()),
                    };
                    Ok(vec![
                        Int(generation as jint),
                        Bool(editable),
                        Int(purpose),
                        notice,
                    ])
                });
            }
            ClientEvent::Clipboard(text) => {
                self.call("onClipboard", "(ILjava/lang/String;)V", |env| {
                    Ok(vec![JArg::string(env, &text)?])
                });
            }
            ClientEvent::ClipboardImage { id, mime } => {
                if let Some(older) = lock(&bridge().fetching).take() {
                    older.abort();
                }
                self.call("onClipboardImage", "(IILjava/lang/String;)V", |env| {
                    Ok(vec![Int(id as jint), JArg::string(env, &mime)?])
                });
            }
            ClientEvent::Network { relayed, label } => {
                self.call("onNetwork", "(IZLjava/lang/String;)V", |env| {
                    Ok(vec![Bool(relayed), JArg::string(env, &label)?])
                });
            }
        }
    }
}

fn string(env: &mut JNIEnv<'_>, s: &JString<'_>) -> Result<String> {
    Ok(env.get_string(s)?.into())
}

fn optional(env: &mut JNIEnv<'_>, s: &JString<'_>) -> Result<Option<String>> {
    if s.is_null() {
        Ok(None)
    } else {
        string(env, s).map(Some)
    }
}

fn norm(v: jint) -> u16 {
    v.clamp(0, 65_535) as u16
}

fn display(
    mode: jint,
    width: jint,
    height: jint,
    refresh_mhz: jint,
    scale: jint,
) -> DisplayPreference {
    let (width, height) = (width.max(64) as u32, height.max(64) as u32);
    let refresh_mhz = refresh_mhz.max(1000) as u32;
    let scale_percent = scale.clamp(50, 400) as u16;
    match mode {
        1 => DisplayPreference::VirtualMatched {
            width,
            height,
            refresh_mhz,
            scale_percent,
        },
        2 => DisplayPreference::IsolatedVirtual {
            width,
            height,
            refresh_mhz,
            scale_percent,
        },
        _ => DisplayPreference::MirrorPhysical,
    }
}

/// `[host, port, fingerprint, name, token, tailscale address]`, or null if the link is not valid.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_akhan157_pane_Native_parseLink(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    link: JString<'_>,
) -> jobjectArray {
    let mut parse = || -> Result<jobjectArray> {
        let uri = PairingUri::parse(&string(&mut env, &link)?)?;
        let fields = [
            uri.host,
            uri.port.to_string(),
            pane_proto::format_fingerprint_compact(&uri.fingerprint_sha256),
            uri.host_name.unwrap_or_default(),
            uri.token.unwrap_or_default(),
            uri.tailscale_ip.unwrap_or_default(),
        ];
        let array = env.new_object_array(6, "java/lang/String", JObject::null())?;
        for (i, field) in fields.iter().enumerate() {
            let field = env.new_string(field)?;
            env.set_object_array_element(&array, i as i32, field)?;
        }
        Ok(array.into_raw())
    };
    parse().unwrap_or(std::ptr::null_mut())
}

/// Returns null, or a message if the session could not even be started.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_io_github_akhan157_pane_Native_connect(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    id: jint,
    key_file: JString<'_>,
    device_name: JString<'_>,
    addresses: JObjectArray<'_>,
    port: jint,
    fingerprint: JString<'_>,
    token: JString<'_>,
    known: jboolean,
    mode: jint,
    width: jint,
    height: jint,
    refresh_mhz: jint,
    scale: jint,
    output: JString<'_>,
    decoders: jni::objects::JIntArray<'_>,
    sound: jboolean,
) -> jni::sys::jstring {
    let mut connect = || -> Result<()> {
        let device_name = string(&mut env, &device_name)?;
        let identity =
            Identity::load_or_generate(Path::new(&string(&mut env, &key_file)?), &device_name)
                .context("this phone's key")?;
        let mut list = Vec::new();
        for i in 0..env.get_array_length(&addresses)? {
            let address = JString::from(env.get_object_array_element(&addresses, i)?);
            list.push(string(&mut env, &address)?);
        }
        let b = bridge();
        let config = ClientConfig {
            addresses: list,
            port: u16::try_from(port).context("port")?,
            host_fingerprint: parse_fingerprint_hex(&string(&mut env, &fingerprint)?)?,
            identity,
            device_name,
            decoders: {
                let mut numbers = vec![0; env.get_array_length(&decoders)? as usize];
                env.get_int_array_region(&decoders, 0, &mut numbers)?;
                let one = |d: &[jint]| pane_proto::Decoder {
                    codec: if d[0] == 0 {
                        VideoCodec::Hevc
                    } else {
                        VideoCodec::H264
                    },
                    max_long: d[1] as u32,
                    max_short: d[2] as u32,
                };
                numbers.chunks_exact(3).map(one).collect()
            },
            display: display(mode, width, height, refresh_mhz, scale),
            mirror_output: optional(&mut env, &output)?,
            pair_token: optional(&mut env, &token)?,
            known: known != 0,
            audio: Some(Arc::new(b.speaker.clone())),
            audio_on: sound != 0,
        };
        let mut session = lock(&b.session);
        *session = None;
        let sink = Arc::new(b.decoder.session());
        let client = Client::start(b.runtime.handle(), config, sink, Arc::new(JavaEvents(id)));
        *session = Some(Session { id, client });
        Ok(())
    };
    match connect() {
        Ok(()) => std::ptr::null_mut(),
        Err(err) => env
            .new_string(format!("{err:#}"))
            .map_or(std::ptr::null_mut(), |s| s.into_raw()),
    }
}

/// Ends session `id`, unless a newer one has replaced it already.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_akhan157_pane_Native_disconnect(
    _: JNIEnv<'_>,
    _: JClass<'_>,
    id: jint,
    end_desktop: jboolean,
) {
    let b = bridge();
    let session = {
        let mut session = lock(&b.session);
        if session.as_ref().is_none_or(|s| s.id != id) {
            return;
        }
        session.take()
    };
    if let Some(Session { client, .. }) = session {
        if end_desktop != 0 {
            client.end_desktop();
            // Dropping the client would cut the message off.
            b.runtime.spawn(async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                drop(client);
            });
        } else {
            client.stop();
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_akhan157_pane_Native_setSurface(
    env: JNIEnv<'_>,
    _: JClass<'_>,
    surface: JObject<'_>,
) {
    let window = if surface.is_null() {
        None
    } else {
        unsafe { Window::from_surface(env.get_raw(), surface.as_raw()) }
    };
    bridge().decoder.set_window(window);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_akhan157_pane_Native_setDisplay(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    mode: jint,
    width: jint,
    height: jint,
    refresh_mhz: jint,
    scale: jint,
    output: JString<'_>,
) {
    let output = optional(&mut env, &output).ok().flatten();
    with_client(|c| c.set_display(display(mode, width, height, refresh_mhz, scale), output));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_akhan157_pane_Native_setPaused(
    _: JNIEnv<'_>,
    _: JClass<'_>,
    paused: jboolean,
) {
    with_client(|c| c.set_paused(paused != 0));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_akhan157_pane_Native_setSound(
    _: JNIEnv<'_>,
    _: JClass<'_>,
    on: jboolean,
) {
    with_client(|c| c.set_audio(on != 0));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_akhan157_pane_Native_networkChanged(
    _: JNIEnv<'_>,
    _: JClass<'_>,
) {
    with_client(Client::network_changed);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_akhan157_pane_Native_pointerMove(
    _: JNIEnv<'_>,
    _: JClass<'_>,
    x: jint,
    y: jint,
) {
    with_client(|c| c.pointer_move(norm(x), norm(y)));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_akhan157_pane_Native_pointerButton(
    _: JNIEnv<'_>,
    _: JClass<'_>,
    x: jint,
    y: jint,
    button: jint,
    pressed: jboolean,
) {
    let button = match button {
        1 => MouseButton::Right,
        2 => MouseButton::Middle,
        3 => MouseButton::Back,
        4 => MouseButton::Forward,
        _ => MouseButton::Left,
    };
    with_client(|c| {
        c.send(ControlMessage::PointerButton {
            seq: c.next_seq(),
            norm_x: norm(x),
            norm_y: norm(y),
            button,
            pressed: pressed != 0,
        });
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_akhan157_pane_Native_scroll(
    _: JNIEnv<'_>,
    _: JClass<'_>,
    dx_120: jint,
    dy_120: jint,
    gesture_end: jboolean,
) {
    with_client(|c| {
        c.send(ControlMessage::Scroll {
            seq: c.next_seq(),
            dx_120,
            dy_120,
            gesture_end: gesture_end != 0,
        });
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_akhan157_pane_Native_key(
    _: JNIEnv<'_>,
    _: JClass<'_>,
    evdev_code: jint,
    pressed: jboolean,
) {
    with_client(|c| {
        c.send(ControlMessage::Key {
            seq: c.next_seq(),
            evdev_code: evdev_code as u16,
            pressed: pressed != 0,
        });
    });
}

/// Replaces text around the caret: deletes, then inserts. Counts are in characters and UTF-8 bytes,
/// because desktop toolkits need one or the other.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_io_github_akhan157_pane_Native_editText(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    focus_generation: jint,
    before_chars: jint,
    before_bytes: jint,
    after_chars: jint,
    after_bytes: jint,
    text: JString<'_>,
) {
    let text = string(&mut env, &text).unwrap_or_default();
    let focus_generation = focus_generation as u32;
    with_client(|c| {
        if before_chars > 0 || after_chars > 0 {
            c.send(ControlMessage::ImeDeleteSurrounding {
                seq: c.next_seq(),
                focus_generation,
                before_bytes: before_bytes.max(0) as u32,
                after_bytes: after_bytes.max(0) as u32,
                before_chars: before_chars.max(0) as u32,
                after_chars: after_chars.max(0) as u32,
            });
        }
        if !text.is_empty() {
            c.send(ControlMessage::ImeCommit {
                seq: c.next_seq(),
                focus_generation,
                text,
            });
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_akhan157_pane_Native_clipboard(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    text: JString<'_>,
) {
    if let Ok(text) = string(&mut env, &text) {
        with_client(|c| c.send(ControlMessage::ClipboardText { text }));
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_akhan157_pane_Native_clipboardImage(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    id: jint,
    mime: JString<'_>,
) {
    if let Ok(mime) = string(&mut env, &mime) {
        with_client(|c| {
            c.send(ControlMessage::ClipboardImage {
                id: id as u32,
                mime,
            })
        });
    }
}

/// Blocks until the image is in the file `path`. False if it could not be fetched.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_akhan157_pane_Native_fetchImage(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    id: jint,
    path: JString<'_>,
) -> jboolean {
    let Ok(path) = string(&mut env, &path) else {
        return 0;
    };
    let mut image = None;
    with_client(|c| image = Some(c.image(id as u32)));
    let Some(image) = image else { return 0 };
    let b = bridge();
    let task = b.runtime.spawn(async move {
        let image = image.await?;
        std::fs::write(path, image)?;
        anyhow::Ok(())
    });
    *lock(&b.fetching) = Some(task.abort_handle());
    match b.runtime.block_on(task) {
        Ok(Ok(())) => 1,
        Ok(Err(err)) => {
            warn!("Image from the PC: {err:#}");
            0
        }
        Err(_) => 0,
    }
}

/// `address:port` where the PC was reached, or null.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_akhan157_pane_Native_remote(
    env: JNIEnv<'_>,
    _: JClass<'_>,
) -> jni::sys::jstring {
    let mut remote = None;
    with_client(|c| remote = c.remote());
    remote
        .and_then(|r| env.new_string(r.to_string()).ok())
        .map_or(std::ptr::null_mut(), |s| s.into_raw())
}

/// `[round trip µs, fps * 10, kbit/s, encode µs, decode µs, total latency µs]`
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_akhan157_pane_Native_stats(
    env: JNIEnv<'_>,
    _: JClass<'_>,
) -> jintArray {
    let mut values = [0; 6];
    with_client(|c| {
        let s = c.stats();
        values = [
            s.rtt_us as jint,
            (s.fps * 10.0) as jint,
            s.kbps as jint,
            s.encode_us as jint,
            s.decode_us as jint,
            s.latency_us as jint,
        ];
    });
    let array = env.new_int_array(6).and_then(|a| {
        env.set_int_array_region(&a, 0, &values)?;
        Ok(a.into_raw())
    });
    array.unwrap_or(std::ptr::null_mut())
}
