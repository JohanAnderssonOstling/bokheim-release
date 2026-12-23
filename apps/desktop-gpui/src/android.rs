use operation_failure::OperationError;
use ui_text::text;

use app::{AppDataLocation, StartupError, host::BackendLaunch};
use gpui_android::{AndroidApp, AndroidPlatform, AndroidPlatformOptions};
use jni::EnvUnowned;
use jni::objects::{JByteArray, JClass, JObject, JString};
use jni::refs::Reference;
use jni::sys::{jboolean, jint, jlong, jstring};
use std::borrow::Cow;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::FromRawFd as _;
use std::path::Path;
use std::rc::Rc;
use std::sync::Once;
use std::sync::mpsc::TrySendError;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};

use crate::{IncomingBook, IncomingBookResult, ReaderActivation, UiLaunchOptions, open_ui};

static INCOMING_FILE_SENDER: OnceLock<async_channel::Sender<IncomingBookResult>> = OnceLock::new();
static READER_LINKS: LazyLock<(async_channel::Sender<ReaderActivation>, async_channel::Receiver<ReaderActivation>)> = LazyLock::new(async_channel::unbounded);
// Queue entries and storage snapshots remain valid if a callback unwinds.
// Recover these locks so a later JNI callback cannot panic on poisoning.
static EARLY_INCOMING_FILES: Mutex<Vec<IncomingBookResult>> = Mutex::new(Vec::new());
static NATIVE_BACK: Mutex<Option<async_channel::Sender<()>>> = Mutex::new(None);
static STAGING_QUEUE: OnceLock<std::sync::mpsc::SyncSender<StagingRequest>> = OnceLock::new();

struct StagingRequest {
    name: String,
    file: File,
}

#[unsafe(no_mangle)]
fn android_main(app: AndroidApp) {
    gpui_android::init_logging();
    if let Err(error) = run_android(app.clone()) {
        log::error!("Could not start Bokheim: {error}");
        finish_activity(&app);
    }
}

fn run_android(app: AndroidApp) -> Result<(), StartupError> {
    let data_dir = app.internal_data_path().ok_or("Android did not provide a private application data directory")?;
    // Retain the application context and class, never an Activity: media
    // commands remain valid after the activity is destroyed or recreated.
    let audio_vm = unsafe { jni::JavaVM::from_raw(app.vm_as_ptr().cast()) };
    let (audio_class, audio_context, load_system_fonts, cache_gpu_pipelines, force_opengl) = audio_vm
        .attach_current_thread(|env| {
            let raw_activity = app.activity_as_ptr() as jni::sys::jobject;
            let activity = unsafe { env.as_cast_raw::<jni::refs::Global<JObject>>(&raw_activity)? };
            let class = env.get_object_class(activity.as_ref())?;
            let class = env.new_global_ref(class)?;
            let context = env.call_method(activity.as_ref(), jni::jni_str!("getApplicationContext"), jni::jni_sig!("()Landroid/content/Context;"), &[])?.l()?;
            let intent = env.call_method(activity.as_ref(), jni::jni_str!("getIntent"), jni::jni_sig!("()Landroid/content/Intent;"), &[])?.l()?;
            let key = JString::from_str(env, "bokheim.input_profile")?;
            if env.call_method(&intent, jni::jni_str!("getBooleanExtra"), jni::jni_sig!("(Ljava/lang/String;Z)Z"), &[jni::objects::JValue::Object(key.as_ref()), jni::objects::JValue::Bool(false)])?.z()? {
                gpui::profiler::input_frame::enable();
            }
            let key = JString::from_str(env, "bokheim.android_system_fonts")?;
            let load_system_fonts = env.call_method(&intent, jni::jni_str!("getBooleanExtra"), jni::jni_sig!("(Ljava/lang/String;Z)Z"), &[jni::objects::JValue::Object(key.as_ref()), jni::objects::JValue::Bool(true)])?.z()?;
            let key = JString::from_str(env, "bokheim.gpu_pipeline_cache")?;
            let cache_gpu_pipelines = env.call_method(&intent, jni::jni_str!("getBooleanExtra"), jni::jni_sig!("(Ljava/lang/String;Z)Z"), &[jni::objects::JValue::Object(key.as_ref()), jni::objects::JValue::Bool(true)])?.z()?;
            let key = JString::from_str(env, "bokheim.force_opengl")?;
            let force_opengl = env.call_method(&intent, jni::jni_str!("getBooleanExtra"), jni::jni_sig!("(Ljava/lang/String;Z)Z"), &[jni::objects::JValue::Object(key.as_ref()), jni::objects::JValue::Bool(false)])?.z()?;
            Ok::<_, jni::errors::Error>((class, env.new_global_ref(context)?, load_system_fonts, cache_gpu_pipelines, force_opengl))
        })
        .map_err(|error| {
            log::error!("could_not_initialize_android_audiobook_bridge: {error}");
            text!(startup::could_not_initialize_android_audiobook_bridge).to_owned()
        })?;
    let library_root = audio_vm.attach_current_thread(|env| {
        let root = env.call_static_method(&audio_class, jni::jni_str!("defaultLibraryLocation"), jni::jni_sig!("(Landroid/content/Context;)Ljava/lang/String;"), &[jni::objects::JValue::Object(audio_context.as_ref())])?.l()?;
        env.cast_local::<JString>(root)?.try_to_string(env)
    })?;
    let (back_sender, back_receiver) = async_channel::unbounded();
    *NATIVE_BACK.lock().unwrap_or_else(PoisonError::into_inner) = Some(back_sender);
    let (incoming_sender, incoming_files) = async_channel::bounded(8);
    INCOMING_FILE_SENDER.set(incoming_sender.clone()).ok();
    for file in std::mem::take(&mut *EARLY_INCOMING_FILES.lock().unwrap_or_else(PoisonError::into_inner)) {
        incoming_sender.try_send(file).ok();
    }
    client_platform_runtime::filesystem::temporary::configure_root(data_dir.join("temporary"))?;
    let storage_vm = audio_vm.clone();
    let storage_refs = audio_vm.attach_current_thread(|env| Ok::<_, jni::errors::Error>((env.new_global_ref(&audio_class)?, env.new_global_ref(&audio_context)?)))?;
    client_platform_runtime::filesystem::configure_documents(move |command| {
        storage_vm
            .attach_current_thread(|env| {
                let command = JString::from_str(env, command)?;
                let response = env
                    .call_static_method(
                        &storage_refs.0,
                        jni::jni_str!("storageCommand"),
                        jni::jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Ljava/lang/String;"),
                        &[jni::objects::JValue::Object(storage_refs.1.as_ref()), jni::objects::JValue::Object(command.as_ref())],
                    )?
                    .l()?;
                env.cast_local::<JString>(response)?.try_to_string(env)
            })
            .map_err(io::Error::other)
    });
    let taxonomy = audio_vm.attach_current_thread(|env| {
        let path = env.call_static_method(&audio_class, jni::jni_str!("taxonomyFile"), jni::jni_sig!("(Landroid/content/Context;)Ljava/lang/String;"), &[jni::objects::JValue::Object(audio_context.as_ref())])?.l()?;
        env.cast_local::<JString>(path)?.try_to_string(env)
    })?;
    subject_projection::bundled::set_path(Path::new(&taxonomy))?;
    let speech_vm = audio_vm.clone();
    let (speech_class, speech_context) = audio_vm.attach_current_thread(|env| Ok::<_, jni::errors::Error>((env.new_global_ref(&audio_class)?, env.new_global_ref(&audio_context)?))).map_err(|error| {
        log::error!("could_not_retain_android_speech_context: {error}");
        text!(startup::could_not_retain_android_speech_context).to_owned()
    })?;
    let speech_refs = Arc::new((speech_class, speech_context));
    let model_refs = speech_refs.clone();
    let model_vm = speech_vm.clone();
    let downloads = model_vm
        .attach_current_thread(|env| {
            let directory = env.call_static_method(&model_refs.0, jni::jni_str!("speechDownloadDirectory"), jni::jni_sig!("(Landroid/content/Context;)Ljava/lang/String;"), &[jni::objects::JValue::Object(model_refs.1.as_ref())])?.l()?;
            env.cast_local::<JString>(directory)?.try_to_string(env)
        })
        .map_err(OperationError::operation)?;
    reader_speech::set_download_directory(downloads.into());
    reader_speech::set_model_preparer(move |voice| {
        model_vm
            .attach_current_thread(|env| {
                let voice = JString::from_str(env, voice.directory_name())?;
                let directory = env
                    .call_static_method(
                        &model_refs.0,
                        jni::jni_str!("speechModelDirectory"),
                        jni::jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Ljava/lang/String;"),
                        &[jni::objects::JValue::Object(model_refs.1.as_ref()), jni::objects::JValue::Object(voice.as_ref())],
                    )?
                    .l()?;
                env.cast_local::<JString>(directory)?.try_to_string(env)
            })
            .map(Into::into)
            .map_err(OperationError::operation)
    });
    let device_vm = speech_vm.clone();
    let device_refs = speech_refs.clone();
    reader_speech::device::initialize(move |command| {
        device_vm
            .attach_current_thread(|env| {
                let command = JString::from_str(env, command)?;
                let response = env
                    .call_static_method(
                        &device_refs.0,
                        jni::jni_str!("localSpeechCommand"),
                        jni::jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Ljava/lang/String;"),
                        &[jni::objects::JValue::Object(device_refs.1.as_ref()), jni::objects::JValue::Object(command.as_ref())],
                    )?
                    .l()?;
                env.cast_local::<JString>(response)?.try_to_string(env)
            })
            .map_err(OperationError::operation)
    });
    let playback_command = Arc::new(move |command: &str, speech: bool| {
        audio_vm
            .attach_current_thread(|env| {
                let command = JString::from_str(env, command)?;
                env.call_static_method(
                    &audio_class,
                    jni::jni_str!("playbackCommand"),
                    jni::jni_sig!("(Landroid/content/Context;Ljava/lang/String;Z)V"),
                    &[jni::objects::JValue::Object(audio_context.as_ref()), jni::objects::JValue::Object(command.as_ref()), jni::objects::JValue::Bool(speech)],
                )?;
                Ok::<_, jni::errors::Error>(())
            })
            .map_err(OperationError::operation)
    });
    let speech_command = playback_command.clone();
    reader_speech::android::initialize(move |command| speech_command(command, true));
    audiobook_player::android::initialize(data_dir.join("audio-playback"), move |command| playback_command(command, false));
    let auth_vm = unsafe { jni::JavaVM::from_raw(app.vm_as_ptr().cast()) };
    let auth_class = auth_vm.attach_current_thread(|env| {
        let raw_activity = app.activity_as_ptr() as jni::sys::jobject;
        let activity = unsafe { env.as_cast_raw::<jni::refs::Global<JObject>>(&raw_activity)? };
        let class = env.get_object_class(activity.as_ref())?;
        env.new_global_ref(class)
    })?;
    browser_ui::android_authentication::initialize(move |command| {
        auth_vm
            .attach_current_thread(|env| {
                let command = JString::from_str(env, command)?;
                env.call_static_method(&auth_class, jni::jni_str!("authenticationCommand"), jni::jni_sig!("(Ljava/lang/String;)V"), &[jni::objects::JValue::Object(command.as_ref())])?;
                Ok::<_, jni::errors::Error>(())
            })
            .map_err(OperationError::operation)
    });
    let browser_vm = unsafe { jni::JavaVM::from_raw(app.vm_as_ptr().cast()) };
    let browser_class = browser_vm.attach_current_thread(|env| {
        let raw_activity = app.activity_as_ptr() as jni::sys::jobject;
        let activity = unsafe { env.as_cast_raw::<jni::refs::Global<JObject>>(&raw_activity)? };
        let context = env.call_method(activity.as_ref(), jni::jni_str!("getApplicationContext"), jni::jni_sig!("()Landroid/content/Context;"), &[])?.l()?;
        let class = env.get_object_class(activity.as_ref())?;
        rustls_platform_verifier::android::init_with_env(env, context)?;
        env.new_global_ref(class)
    })?;
    embedded_browser_ui::android::initialize(
        move |command| {
            browser_vm
                .attach_current_thread(|env| {
                    let command = JString::from_str(env, command)?;
                    env.call_static_method(&browser_class, jni::jni_str!("bookBrowserCommand"), jni::jni_sig!("(Ljava/lang/String;)V"), &[jni::objects::JValue::Object(command.as_ref())])?;
                    Ok::<_, jni::errors::Error>(())
                })
                .map_err(OperationError::operation)
        },
        embedded_browser::android::receive,
    );
    embedded_browser::android::initialize(embedded_browser_ui::android::command);
    gpui_platform::android_init(app.clone());
    static PANIC_LOGGING: Once = Once::new();
    PANIC_LOGGING.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            log::error!("Android panic: {info}\n{}", std::backtrace::Backtrace::force_capture());
            previous(info);
        }));
    });

    embedded_browser::configure(data_dir.join("browser"));
    let update_vm = unsafe { jni::JavaVM::from_raw(app.vm_as_ptr().cast()) };
    let (update_class, update_context, self_updates_enabled) = update_vm
        .attach_current_thread(|env| {
            let raw_activity = app.activity_as_ptr() as jni::sys::jobject;
            let activity = unsafe { env.as_cast_raw::<jni::refs::Global<JObject>>(&raw_activity)? };
            let class = env.get_object_class(activity.as_ref())?;
            let class = env.new_global_ref(class)?;
            let self_updates_enabled = env.call_static_method(&class, jni::jni_str!("isSelfUpdateEnabled"), jni::jni_sig!("()Z"), &[])?.z()?;
            let context = env.call_method(activity.as_ref(), jni::jni_str!("getApplicationContext"), jni::jni_sig!("()Landroid/content/Context;"), &[])?.l()?;
            Ok::<_, jni::errors::Error>((class, env.new_global_ref(context)?, self_updates_enabled))
        })
        .map_err(|error| {
            log::error!("could_not_initialize_android_update_bridge: {error}");
            text!(startup::could_not_initialize_android_update_bridge).to_owned()
        })?;
    if self_updates_enabled {
        crate::android_updates::initialize(&data_dir, move |command| {
            update_vm
                .attach_current_thread(|env| {
                    let command = JString::from_str(env, command)?;
                    let result = env.call_static_method(
                        &update_class,
                        jni::jni_str!("updateCommand"),
                        jni::jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Ljava/lang/String;"),
                        &[jni::objects::JValue::Object(update_context.as_ref()), jni::objects::JValue::Object(command.as_ref())],
                    );
                    if env.exception_check() {
                        env.exception_describe();
                        env.exception_clear();
                    }
                    let value = result?.l()?;
                    env.cast_local::<JString>(value)?.try_to_string(env)
                })
                .map_err(OperationError::operation)
        })?;
    }
    let incoming_directory = data_dir.join("incoming");
    std::fs::create_dir_all(&incoming_directory)?;
    let (staging_sender, staging_receiver) = std::sync::mpsc::sync_channel::<StagingRequest>(2);
    STAGING_QUEUE.set(staging_sender).ok();
    std::thread::Builder::new().name("incoming-book".to_owned()).spawn(move || {
        cleanup_abandoned_incoming_files(&incoming_directory);
        for request in staging_receiver {
            let path = incoming_directory.join(format!("{}.part", uuid::Uuid::new_v4()));
            match crate::stage_incoming_book(request.file, &path) {
                Ok(()) => deliver_incoming_file(Ok(IncomingBook { name: request.name, path })),
                Err(error) => {
                    let _ = std::fs::remove_file(path);
                    deliver_incoming_file(Err(error));
                }
            }
        }
    })?;
    let backend_context = BackendLaunch::initialize(AppDataLocation::native_path(data_dir)).map_err(|error| {
        log::error!("failed_to_initialize_android_app_data_directory: {error}");
        text!(startup::failed_to_initialize_android_app_data_directory).to_owned()
    })?;
    let backend_context = backend_context.with_library_storage(library_root.into());

    // Start the UI with bundled fonts. Device font I/O and registration run
    // in the background after the application window has been installed.
    let platform = AndroidPlatform::new_with_options(
        false,
        AndroidPlatformOptions { load_system_fonts: false, system_font_fallback: "Noto Sans".into(), cache_gpu_pipelines, graphics_backends: force_opengl.then_some(gpui_android::wgpu::Backends::GL) },
    );
    let application = gpui::Application::with_platform(Rc::new(platform)).with_assets(ui_components::Assets);
    let font_assets = app.asset_manager();
    application.run(move |cx| {
        ui_components::configure_bundled_font_source(
            move |name| {
                let path = CString::new(format!("fonts/{name}")).map_err(OperationError::operation)?;
                let mut asset = font_assets.open(&path).ok_or_else(|| format!("bundled font asset is missing: {name}"))?;
                let mut bytes = Vec::with_capacity(asset.length());
                asset.read_to_end(&mut bytes).map_err(|error| OperationError::operation(error).context(format!("read bundled font {name}")))?;
                Ok(Cow::Owned(bytes))
            },
            cx,
        );
        if load_system_fonts {
            cx.load_system_fonts(gpui_android::load_system_fonts);
        } else {
            cx.set_global(gpui::SystemFontFamilies(vec!["NV Garamond".into(), "Raleway".into(), "Bodoni Moda".into()]));
        }
        cx.set_global(browser_ui::AndroidStoragePolicy { all_files_access_available: false, all_files_access_granted: false });
        // The browser opens the selected library. Keep other library opens and
        // account work from competing with its first listing for the global lock.
        let initial_content = browser_ui::android_startup::wait_for_initial_content(cx);
        let opened = open_ui(backend_context, UiLaunchOptions::MOBILE, Some(incoming_files), cx);
        if let Some((root, _)) = opened.clone() {
            crate::forward_reader_links(READER_LINKS.1.clone(), root, cx);
        }
        if opened.is_none() {
            log::error!("failed to open the Android application UI");
            finish_activity(&app);
            cx.quit();
            return;
        }
        if let Some((root, _)) = opened.clone() {
            let back_app = app.clone();
            cx.spawn(async move |cx| {
                while back_receiver.recv().await.is_ok() {
                    // This is navigation, not a synthetic keyboard event.
                    if matches!(root.update_in(cx, |root, window, cx| root.native_back(window, cx)), Ok(false)) {
                        finish_activity(&back_app);
                    }
                }
            })
            .detach();
        }
        if opened.is_some() {
            if let Err(error) = crate::android_updates::healthy() {
                log::error!("failed to commit Android update startup: {error}");
                finish_activity(&app);
                cx.quit();
                return;
            }
            if let Some((_, backend)) = opened {
                cx.spawn(async move |_| {
                    let _ = initial_content.recv().await;
                    backend.start_background();
                })
                .detach();
            }
        }
    });
    Ok(())
}

fn finish_activity(app: &AndroidApp) {
    let activity_app = app.clone();
    app.run_on_java_main_thread(Box::new(move || {
        let vm = unsafe { jni::JavaVM::from_raw(activity_app.vm_as_ptr().cast()) };
        let result = vm.attach_current_thread(|env| {
            let raw = activity_app.activity_as_ptr() as jni::sys::jobject;
            let activity = unsafe { env.as_cast_raw::<jni::refs::Global<JObject>>(&raw)? };
            env.call_method(activity.as_ref(), jni::jni_str!("finish"), jni::jni_sig!("()V"), &[])?;
            Ok::<_, jni::errors::Error>(())
        });
        if let Err(error) = result {
            log::error!("Could not finish Android activity: {error}");
        }
    }));
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_MainActivity_nativeBackPressed(_env: EnvUnowned<'_>, _activity: JObject<'_>) {
    if let Some(sender) = NATIVE_BACK.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
        let _ = sender.try_send(());
    }
}

// Keep the Java callback ABI available in builds without provider support.

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_UpdateMetadata_nativeJson<'caller>(mut unowned_env: EnvUnowned<'caller>, _class: jni::objects::JClass<'caller>) -> jni::sys::jstring {
    unowned_env
        .with_env(|env| -> jni::errors::Result<jni::sys::jstring> {
            match crate::update_metadata::json() {
                Ok(json) => Ok(env.new_string(json)?.into_raw()),
                Err(error) => {
                    log::error!("Could not read Android update metadata: {error}");
                    Ok(std::ptr::null_mut())
                }
            }
        })
        .resolve::<jni::errors::LogErrorAndDefault>()
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_UpdateMigrationService_nativePrepare<'caller>(mut unowned_env: EnvUnowned<'caller>, _class: JObject<'caller>, job: JString<'caller>, taxonomy: JString<'caller>) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            let path = job.try_to_string(env)?;
            let taxonomy = taxonomy.try_to_string(env)?;
            if let Err(error) = subject_projection::bundled::set_path(Path::new(&taxonomy)) {
                log::error!("Android bundled taxonomy failed: {error}");
                return Ok(());
            }
            if let Err(error) = native_update_host::prepare_candidate(Path::new(&path), env!("CARGO_PKG_VERSION")) {
                // No result file is produced on failure. The parent waits for helper
                // process death before reading it or touching a live database.
                log::error!("Android update candidate failed: {error}");
            }
            Ok(())
        })
        .resolve::<jni::errors::LogErrorAndDefault>();
}

fn deliver_incoming_file(file: IncomingBookResult) {
    if let Some(sender) = INCOMING_FILE_SENDER.get() {
        if let Err(error) = sender.try_send(file) {
            if let Ok(file) = error.into_inner() {
                let _ = std::fs::remove_file(file.path);
            }
        }
    } else {
        EARLY_INCOMING_FILES.lock().unwrap_or_else(PoisonError::into_inner).push(file);
    }
}

fn cleanup_abandoned_incoming_files(directory: &Path) {
    let cutoff = std::time::SystemTime::now().checked_sub(std::time::Duration::from_secs(24 * 60 * 60));
    let Ok(entries) = std::fs::read_dir(directory) else { return };
    for entry in entries.flatten() {
        let stale = cutoff.is_some_and(|cutoff| entry.metadata().ok().and_then(|metadata| metadata.modified().ok()).is_some_and(|modified| modified <= cutoff));
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_MainActivity_nativeOpenReaderLink<'caller>(mut unowned_env: EnvUnowned<'caller>, _activity: JObject<'caller>, url: JString<'caller>) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            let url = url.try_to_string(env)?;
            let _ = READER_LINKS.0.try_send(vec![url].into());
            Ok(())
        })
        .resolve::<jni::errors::LogErrorAndDefault>();
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_MainActivity_nativeOpenBook<'caller>(mut unowned_env: EnvUnowned<'caller>, _activity: JObject<'caller>, name: JString<'caller>, file_descriptor: jint) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            if file_descriptor < 0 {
                log::error!("Android returned an invalid incoming book descriptor");
                return Ok(());
            }
            // SAFETY: ParcelFileDescriptor.detachFd transfers ownership of
            // this valid descriptor from Java to the native caller.
            let file = unsafe { File::from_raw_fd(file_descriptor) };
            let name = name.try_to_string(env)?;
            let request = StagingRequest { name, file };
            match STAGING_QUEUE.get().map(|queue| queue.try_send(request)) {
                Some(Ok(())) => {}
                Some(Err(error)) => {
                    let request = match error {
                        TrySendError::Full(request) | TrySendError::Disconnected(request) => request,
                    };
                    deliver_incoming_file(Err(std::io::Error::other(format!(text!(startup::could_not_queue_incoming_book_queue_is_full_or_stopped), request.name))));
                }
                None => deliver_incoming_file(Err(std::io::Error::other(text!(startup::incoming_book_worker_is_not_initialized)))),
            }
            Ok(())
        })
        .resolve::<jni::errors::LogErrorAndDefault>();
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_MainActivity_nativeSelectedFileDescriptor<'caller>(mut unowned_env: EnvUnowned<'caller>, _activity: JObject<'caller>, request_id: jlong, name: JString<'caller>, file_descriptor: jint) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            if file_descriptor < 0 {
                gpui_android::complete_file_prompt(request_id as u64, Some(anyhow::anyhow!("Android returned an invalid file descriptor")), false);
                return Ok(());
            }
            // SAFETY: ParcelFileDescriptor.detachFd transfers ownership of
            // this valid descriptor from Java to the native caller.
            let file = unsafe { File::from_raw_fd(file_descriptor) };
            let name = name.try_to_string(env)?;
            gpui_android::selected_file_descriptor(request_id as u64, name, file);
            Ok(())
        })
        .resolve::<jni::errors::LogErrorAndDefault>();
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_MainActivity_nativeFilePromptResult<'caller>(mut unowned_env: EnvUnowned<'caller>, _activity: JObject<'caller>, request_id: jlong, error: JString<'caller>, cancelled: jboolean) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            let error = if error.is_null() {
                None
            } else {
                let message = error.try_to_string(env)?;
                Some(anyhow::Error::new(serde_json::from_str::<OperationError>(&message).unwrap_or_else(|_| OperationError::from(message))))
            };
            gpui_android::complete_file_prompt(request_id as u64, error, cancelled);
            Ok(())
        })
        .resolve::<jni::errors::LogErrorAndDefault>();
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_MainActivity_nativeSelectedDirectoryRoot<'caller>(mut unowned_env: EnvUnowned<'caller>, _activity: JObject<'caller>, request_id: jlong, name: JString<'caller>) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            gpui_android::selected_directory_root(request_id as u64, name.try_to_string(env)?);
            Ok(())
        })
        .resolve::<jni::errors::LogErrorAndDefault>();
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_MainActivity_nativeSelectedDirectoryLocalRoot<'caller>(mut unowned_env: EnvUnowned<'caller>, _activity: JObject<'caller>, request_id: jlong, path: JString<'caller>) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            gpui_android::selected_directory_local_root(request_id as u64, path.try_to_string(env)?.into());
            Ok(())
        })
        .resolve::<jni::errors::LogErrorAndDefault>();
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_MainActivity_nativeDirectoryPromptResult<'caller>(mut unowned_env: EnvUnowned<'caller>, _activity: JObject<'caller>, request_id: jlong, error: JString<'caller>, cancelled: jboolean) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            let error = if error.is_null() {
                None
            } else {
                let message = error.try_to_string(env)?;
                Some(anyhow::Error::new(serde_json::from_str::<OperationError>(&message).unwrap_or_else(|_| OperationError::from(message))))
            };
            gpui_android::complete_directory_prompt(request_id as u64, error, cancelled);
            Ok(())
        })
        .resolve::<jni::errors::LogErrorAndDefault>();
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_MainActivity_nativeVolumeButton<'caller>(mut unowned_env: EnvUnowned<'caller>, _activity: JObject<'caller>, next: jboolean) {
    unowned_env
        .with_env(|_| -> jni::errors::Result<()> {
            gpui_android::volume_button_pressed(next);
            Ok(())
        })
        .resolve::<jni::errors::LogErrorAndDefault>();
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_MainActivity_nativeWindowInsets<'caller>(
    mut unowned_env: EnvUnowned<'caller>, _activity: JObject<'caller>, safe_left: jint, safe_top: jint, safe_right: jint, safe_bottom: jint, ime_left: jint, ime_top: jint, ime_right: jint, ime_bottom: jint,
) {
    unowned_env
        .with_env(|_| -> jni::errors::Result<()> {
            gpui_android::window_insets_changed(safe_left, safe_top, safe_right, safe_bottom, ime_left, ime_top, ime_right, ime_bottom);
            Ok(())
        })
        .resolve::<jni::errors::LogErrorAndDefault>();
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_MainActivity_nativeReaderChromeRevealed<'caller>(mut unowned_env: EnvUnowned<'caller>, _activity: JObject<'caller>) {
    unowned_env
        .with_env(|_| -> jni::errors::Result<()> {
            gpui_android::reader_chrome_revealed();
            Ok(())
        })
        .resolve::<jni::errors::LogErrorAndDefault>();
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_DeviceSpeech_nativeBegin(_env: EnvUnowned<'_>, _class: JClass<'_>, id: jlong, rate: jint, encoding: jint, channels: jint) -> jboolean {
    id > 0 && rate > 0 && reader_speech::device::started(id as u64, rate as u32, encoding, channels)
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_DeviceSpeech_nativeAudio<'caller>(mut unowned_env: EnvUnowned<'caller>, _class: JClass<'caller>, id: jlong, bytes: JByteArray<'caller>) -> jboolean {
    unowned_env
        .with_env(|env| -> jni::errors::Result<_> {
            if id <= 0 || bytes.len(env)? > 32 * 1024 * 1024 {
                return Ok(false);
            }
            Ok(reader_speech::device::audio(id as u64, &env.convert_byte_array(&bytes)?))
        })
        .resolve::<jni::errors::LogErrorAndDefault>()
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_DeviceSpeech_nativeComplete<'caller>(mut unowned_env: EnvUnowned<'caller>, _class: JClass<'caller>, id: jlong, error: JString<'caller>) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            let error = if error.is_null() { None } else { Some(error.try_to_string(env)?) };
            if id > 0 {
                reader_speech::device::complete(id as u64, error.map(|error| serde_json::from_str(&error).unwrap_or_else(|_| reader_speech::SpeechError::from(error))));
            }
            Ok(())
        })
        .resolve::<jni::errors::LogErrorAndDefault>();
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_SpeechPlayer_nativeState<'caller>(mut unowned_env: EnvUnowned<'caller>, _class: JClass<'caller>, id: jlong) -> jstring {
    unowned_env
        .with_env(|env| -> jni::errors::Result<_> {
            let state = reader_speech::android::snapshot(id as u64).unwrap_or_default();
            Ok(JString::from_str(env, state)?.into_raw())
        })
        .resolve::<jni::errors::LogErrorAndDefault>()
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_SpeechPlayer_nativeControl<'caller>(mut unowned_env: EnvUnowned<'caller>, _class: JClass<'caller>, id: jlong, command: JString<'caller>) -> jboolean {
    unowned_env
        .with_env(|env| -> jni::errors::Result<_> {
            let command = command.try_to_string(env)?;
            Ok(reader_speech::android::control(id as u64, &command) as jboolean)
        })
        .resolve::<jni::errors::LogErrorAndDefault>()
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_PlaybackService_nativePlaybackState<'caller>(mut unowned_env: EnvUnowned<'caller>, _class: jni::objects::JClass<'caller>, state: JString<'caller>) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            audiobook_player::android::playback_state(&state.try_to_string(env)?);
            Ok(())
        })
        .resolve::<jni::errors::LogErrorAndDefault>();
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_PlaybackService_nativeInterruptAudio(_env: EnvUnowned<'_>, _class: jni::objects::JClass<'_>, id: jni::sys::jlong) {
    if id > 0 {
        audiobook_player::android::interrupt_source(id as u64);
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_PlaybackService_nativeReadAudio<'caller>(
    mut unowned_env: EnvUnowned<'caller>, _class: JClass<'caller>, id: jlong, offset: jlong, buffer: JByteArray<'caller>, buffer_offset: jint, length: jint,
) -> jint {
    unowned_env
        .with_env(|env| -> jni::errors::Result<jint> {
            if id <= 0 || offset < 0 || buffer.is_null() || buffer_offset < 0 || !(0..=256 * 1024).contains(&length) {
                return Ok(-1);
            }
            let buffer_length = buffer.len(env)?;
            if buffer_offset as usize > buffer_length || length as usize > buffer_length - buffer_offset as usize {
                return Ok(-1);
            }
            match audiobook_player::android::read_source(id as u64, offset as u64, length as usize) {
                Ok(bytes) => {
                    // SAFETY: u8 and JNI's i8 have identical layout and accept every bit pattern.
                    // This borrowed view avoids allocating a signed-byte copy of the audio data.
                    let signed_bytes = unsafe { std::slice::from_raw_parts(bytes.as_ptr().cast::<i8>(), bytes.len()) };
                    // Copy only after the potentially blocking read; never pin Java memory across I/O.
                    buffer.set_region(env, buffer_offset, signed_bytes)?;
                    Ok(bytes.len() as jint)
                }
                Err(error) => {
                    log::warn!("Could not read Android audiobook: {error}");
                    Ok(-1)
                }
            }
        })
        .resolve::<jni::errors::LogErrorAndDefault>()
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_MainActivity_nativeAuthenticationRequest<'caller>(mut unowned_env: EnvUnowned<'caller>, _activity: JObject<'caller>, id: jlong, message: JString<'caller>) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            browser_ui::android_authentication::receive(id as u64, &message.try_to_string(env)?);
            Ok(())
        })
        .resolve::<jni::errors::LogErrorAndDefault>();
}

#[unsafe(no_mangle)]
extern "system" fn Java_se_bokheim_reader_gpui_MainActivity_nativeBookBrowserEvent<'caller>(mut unowned_env: EnvUnowned<'caller>, _class: jni::objects::JClass<'caller>, id: jlong, message: JString<'caller>) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            embedded_browser_ui::android::receive(id as u64, &message.try_to_string(env)?);
            Ok(())
        })
        .resolve::<jni::errors::LogErrorAndDefault>();
}
