//! The Android backend, through JNI calls on `android.content.ClipboardManager`.

use jni::objects::{Global, JObject, JString, JValue};
use jni::vm::JavaVM;
use jni::{Env, jni_sig, jni_str};

use super::{Backend, Failure, Kind};
use crate::error::{Error, ErrorKind, Result};
use crate::{Image, Options, Selection};

pub(crate) struct Android {
    vm: JavaVM,
    manager: Global<JObject<'static>>,
    sdk: i32,
    sensitive: bool,
}

impl Android {
    pub(crate) fn new(options: &Options, _failure: Failure) -> Result<Android> {
        if options.selection != Selection::Clipboard {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "Android has only the system clipboard",
            ));
        }
        let context = ndk_context::android_context();
        // SAFETY: ndk-context holds a valid JavaVM pointer once the app initializes it.
        let vm = unsafe { JavaVM::from_raw(context.vm().cast()) };
        let (manager, sdk) = vm
            .attach_current_thread(|env| -> jni::errors::Result<_> {
                // SAFETY: ndk-context owns this global reference for the life of the
                // process, and a `JObject` never deletes the reference it wraps.
                let context = unsafe { JObject::from_raw(env, context.context().cast()) };
                let name = env.new_string("clipboard")?;
                let manager = env
                    .call_method(
                        &context,
                        jni_str!("getSystemService"),
                        jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
                        &[JValue::Object(&name)],
                    )?
                    .l()?;
                if manager.is_null() {
                    return Err(jni::errors::Error::NullPtr("ClipboardManager"));
                }
                let sdk = env
                    .get_static_field(
                        jni_str!("android/os/Build$VERSION"),
                        jni_str!("SDK_INT"),
                        jni_sig!("I"),
                    )?
                    .i()?;
                Ok((env.new_global_ref(manager)?, sdk))
            })
            .map_err(os)?;
        Ok(Android {
            vm,
            manager,
            sdk,
            sensitive: options.sensitive,
        })
    }

    /// Runs `f` on an attached thread in a new local reference frame. A Java
    /// exception is cleared and becomes `Os`.
    fn call<T>(&self, f: impl FnOnce(&mut Env, &JObject) -> jni::errors::Result<T>) -> Result<T> {
        self.vm
            .attach_current_thread(|env| f(env, &self.manager))
            .map_err(os)
    }

    fn clear(&self) -> Result<()> {
        if self.sdk < 28 {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "clearing the clipboard needs Android 9 (API 28) or later",
            ));
        }
        self.call(|env, manager| {
            env.call_method(manager, jni_str!("clearPrimaryClip"), jni_sig!("()V"), &[])?;
            Ok(())
        })
    }
}

impl Backend for Android {
    fn formats(&self) -> Result<Vec<String>> {
        self.call(|env, manager| {
            let description = env
                .call_method(
                    manager,
                    jni_str!("getPrimaryClipDescription"),
                    jni_sig!("()Landroid/content/ClipDescription;"),
                    &[],
                )?
                .l()?;
            if description.is_null() {
                return Ok(Vec::new());
            }
            let count = env
                .call_method(
                    &description,
                    jni_str!("getMimeTypeCount"),
                    jni_sig!("()I"),
                    &[],
                )?
                .i()?;
            (0..count)
                .map(|index| {
                    let mime = env
                        .call_method(
                            &description,
                            jni_str!("getMimeType"),
                            jni_sig!("(I)Ljava/lang/String;"),
                            &[JValue::Int(index)],
                        )?
                        .l()?;
                    string(env, mime)
                })
                .collect()
        })
    }

    fn get(&self, kind: Kind<'_>) -> Result<Option<Vec<u8>>> {
        if !matches!(kind, Kind::Text | Kind::Html) {
            return Err(unsupported(&kind));
        }
        self.call(|env, manager| {
            let clip = env
                .call_method(
                    manager,
                    jni_str!("getPrimaryClip"),
                    jni_sig!("()Landroid/content/ClipData;"),
                    &[],
                )?
                .l()?;
            if clip.is_null() {
                return Ok(None);
            }
            let count = env
                .call_method(&clip, jni_str!("getItemCount"), jni_sig!("()I"), &[])?
                .i()?;
            if count == 0 {
                return Ok(None);
            }
            let item = env
                .call_method(
                    &clip,
                    jni_str!("getItemAt"),
                    jni_sig!("(I)Landroid/content/ClipData$Item;"),
                    &[JValue::Int(0)],
                )?
                .l()?;
            let value = if let Kind::Text = kind {
                let text = env
                    .call_method(
                        &item,
                        jni_str!("getText"),
                        jni_sig!("()Ljava/lang/CharSequence;"),
                        &[],
                    )?
                    .l()?;
                if text.is_null() {
                    return Ok(None);
                }
                env.call_method(
                    &text,
                    jni_str!("toString"),
                    jni_sig!("()Ljava/lang/String;"),
                    &[],
                )?
                .l()?
            } else {
                env.call_method(
                    &item,
                    jni_str!("getHtmlText"),
                    jni_sig!("()Ljava/lang/String;"),
                    &[],
                )?
                .l()?
            };
            if value.is_null() {
                return Ok(None);
            }
            Ok(Some(string(env, value)?.into_bytes()))
        })
    }

    fn get_image(&self) -> Result<Option<Image>> {
        Err(unsupported(&Kind::Png))
    }

    fn set(&self, items: &[(Kind<'_>, &[u8])]) -> Result<()> {
        let (text, html) = match items {
            [] => return self.clear(),
            [(Kind::Text, text)] => (text, None),
            [(Kind::Html, html), (Kind::Text, text)] => (text, Some(html)),
            _ => return Err(unsupported(&items[0].0)),
        };
        let text = String::from_utf8_lossy(text);
        let html = html.map(|html| String::from_utf8_lossy(html));
        let sensitive = self.sensitive && self.sdk >= 33;
        self.call(|env, manager| {
            let label = env.new_string("")?;
            let text = env.new_string(&text)?;
            let clip = match &html {
                None => env.call_static_method(
                    jni_str!("android/content/ClipData"),
                    jni_str!("newPlainText"),
                    jni_sig!(
                        "(Ljava/lang/CharSequence;Ljava/lang/CharSequence;)Landroid/content/ClipData;"
                    ),
                    &[JValue::Object(&label), JValue::Object(&text)],
                )?,
                Some(html) => {
                    let html = env.new_string(html)?;
                    env.call_static_method(
                        jni_str!("android/content/ClipData"),
                        jni_str!("newHtmlText"),
                        jni_sig!(
                            "(Ljava/lang/CharSequence;Ljava/lang/CharSequence;Ljava/lang/String;)Landroid/content/ClipData;"
                        ),
                        &[
                            JValue::Object(&label),
                            JValue::Object(&text),
                            JValue::Object(&html),
                        ],
                    )?
                }
            }
            .l()?;
            if sensitive {
                let extras = env.new_object(
                    jni_str!("android/os/PersistableBundle"),
                    jni_sig!("()V"),
                    &[],
                )?;
                let key = env.new_string("android.content.extra.IS_SENSITIVE")?;
                env.call_method(
                    &extras,
                    jni_str!("putBoolean"),
                    jni_sig!("(Ljava/lang/String;Z)V"),
                    &[JValue::Object(&key), JValue::Bool(true)],
                )?;
                let description = env
                    .call_method(
                        &clip,
                        jni_str!("getDescription"),
                        jni_sig!("()Landroid/content/ClipDescription;"),
                        &[],
                    )?
                    .l()?;
                env.call_method(
                    &description,
                    jni_str!("setExtras"),
                    jni_sig!("(Landroid/os/PersistableBundle;)V"),
                    &[JValue::Object(&extras)],
                )?;
            }
            env.call_method(
                manager,
                jni_str!("setPrimaryClip"),
                jni_sig!("(Landroid/content/ClipData;)V"),
                &[JValue::Object(&clip)],
            )?;
            Ok(())
        })
    }
}

fn string(env: &mut Env, object: JObject) -> jni::errors::Result<String> {
    env.cast_local::<JString>(object)?.try_to_string(env)
}

fn os(error: jni::errors::Error) -> Error {
    Error::new(ErrorKind::Os, error.to_string())
}

fn unsupported(kind: &Kind<'_>) -> Error {
    let message = match kind {
        Kind::Raw(name) => format!(
            "Android clipboard data holds no raw bytes, so format {name:?} is not available"
        ),
        Kind::Png => "Android has no clipboard image type".to_owned(),
        Kind::Rtf => "Android has no clipboard RTF type".to_owned(),
        Kind::Files => "Android has no clipboard file list type".to_owned(),
        Kind::Text | Kind::Html => "Android cannot write this item combination".to_owned(),
    };
    Error::new(ErrorKind::Unsupported, message)
}
