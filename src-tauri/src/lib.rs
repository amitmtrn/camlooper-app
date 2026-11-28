// Learn more about Tauri commands at https://tauri.app/develop/calling-rust/
pub mod virtual_camera;
mod frame_walk;
pub mod idle_feed;
pub mod pipeline;
mod preview;
mod video_processor;
mod video_upload;
mod camera_capture;
mod installer_language;
#[cfg(target_os = "macos")]
mod macos_virtual_camera;
mod meeting;
pub mod remote;
mod tray;
#[cfg(target_os = "windows")]
mod softcam_register;
#[cfg(target_os = "windows")]
mod windows_virtual_camera;

/// The ffmpeg the app runs off Windows (PATH on Linux, the bundled build on macOS). Public
/// for the headless dev tools in `examples/`.
#[cfg(not(target_os = "windows"))]
pub use camera_capture::system_ffmpeg;

use tauri::Emitter;
use virtual_camera::{VirtualCameraConfig, VirtualCameraStatus};
use video_processor::{VideoInfo, StreamStatus, PerformanceMetrics, LoopSettings};

use video_upload::{StreamUploadResponse, ChunkUploadRequest, ChunkUploadResponse};

// Virtual Camera Commands
#[tauri::command]
async fn start_virtual_camera(
    app: tauri::AppHandle,
    config: Option<VirtualCameraConfig>,
) -> Result<VirtualCameraStatus, String> {
    virtual_camera::start_virtual_camera(config, app)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn stop_virtual_camera() -> Result<VirtualCameraStatus, String> {
    virtual_camera::stop_virtual_camera()
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_virtual_camera_status() -> VirtualCameraStatus {
    virtual_camera::get_virtual_camera_status().await
}

/// Set the output resolution before anything starts, so the MJPEG stage renders at the
/// size the camera will emit. Needed as its own command because playback can begin before
/// the camera is enabled, and the two must not disagree.
#[tauri::command]
async fn set_output_resolution(width: u32, height: u32) {
    virtual_camera::set_output_resolution(width, height);
}

#[tauri::command]
async fn list_video_devices() -> Result<Vec<String>, String> {
    virtual_camera::list_video_devices()
        .await
        .map_err(|e| e.to_string())
}

/// Ensure the v4l2loopback module is loaded and a CamLooper virtual-camera device exists,
/// escalating (one polkit prompt) only if it isn't already loaded. Called from the frontend
/// before enabling the camera so the module "just works" regardless of how CamLooper was
/// installed (apt repo, dpkg, AppImage). Mirrors the Windows `ensure_softcam_registered`.
/// Compiled for all non-Windows targets (the shared handler list includes macOS); non-Linux
/// Unix returns `Ready` since there's no kernel module to load there.
#[cfg(not(target_os = "windows"))]
#[tauri::command]
async fn ensure_v4l2loopback() -> virtual_camera::VcamSetupOutcome {
    virtual_camera::ensure_loopback_ready().await
}

/// macOS: make sure the Camera Extension is installed, asking macOS to install it and
/// opening System Settings when the user has to approve it. Returns `ready`,
/// `needsApproval`, `unavailable` (a build with no extension, e.g. `tauri dev`) or `failed`.
/// Compiled for all non-Windows targets because the handler list is shared; Linux has no
/// such step and always reports `ready`.
#[cfg(not(target_os = "windows"))]
#[tauri::command]
async fn ensure_macos_camera_extension() -> String {
    #[cfg(target_os = "macos")]
    {
        tokio::task::spawn_blocking(macos_virtual_camera::ensure_extension)
            .await
            .map(|state| state.as_str())
            .unwrap_or("failed")
            .to_string()
    }
    #[cfg(not(target_os = "macos"))]
    {
        "ready".to_string()
    }
}

/// macOS: whether the user has approved the Camera Extension yet. Polled by the approval
/// gate. Always true elsewhere.
#[cfg(not(target_os = "windows"))]
#[tauri::command]
async fn macos_camera_extension_approved() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos_virtual_camera::extension_approved()
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// macOS: reopen the System Settings pane where the extension is approved.
#[cfg(not(target_os = "windows"))]
#[tauri::command]
async fn open_macos_extension_settings() {
    #[cfg(target_os = "macos")]
    macos_virtual_camera::open_extension_settings();
}

// Windows Softcam Management Commands
/// Ensure the softcam DirectShow driver is registered, elevating (one UAC prompt) only if
/// it isn't already. Called from the frontend before enabling the virtual camera so the
/// per-user Store build can register on first use; a no-op on the perMachine build where
/// the installer already registered it.
#[cfg(target_os = "windows")]
#[tauri::command]
async fn ensure_softcam_registered() -> softcam_register::RegisterOutcome {
    tokio::task::spawn_blocking(softcam_register::ensure_registered)
        .await
        .unwrap_or(softcam_register::RegisterOutcome::Failed)
}

// New Streaming Video Upload Commands
#[tauri::command]
async fn start_stream_upload(filename: String, file_size: u64, chunk_size: usize) -> Result<StreamUploadResponse, String> {
    if !video_upload::is_supported_video_format(&filename) {
        return Err("Unsupported video format".to_string());
    }
    
    video_upload::start_stream_upload(filename, file_size, chunk_size)
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn upload_chunk_stream(request: ChunkUploadRequest) -> Result<ChunkUploadResponse, String> {
    video_upload::upload_chunk_stream(request)
        .map_err(|e| e.to_string())
}

// Video Processing Commands
#[tauri::command]
async fn load_video_file(file_path: String) -> Result<VideoInfo, String> {
    let video_info = video_processor::load_video_file(file_path)
        .await
        .map_err(|e| e.to_string())?;
    // A video received from the phone is kept only while it is the loaded one.
    remote::stream::commands::sweep_unused_phone_videos().await;
    Ok(video_info)
}

#[tauri::command]
async fn start_video_stream() -> Result<(), String> {
    video_processor::start_video_stream()
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn pause_video_stream() -> Result<(), String> {
    video_processor::pause_video_stream()
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn stop_video_stream() -> Result<(), String> {
    video_processor::stop_video_stream()
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_video_stream_status() -> StreamStatus {
    video_processor::get_video_stream_status().await
}

#[tauri::command]
async fn set_video_loop_settings(
    loop_count: u32,
    auto_start: bool,
    natural_motion: bool,
) -> Result<(), String> {
    video_processor::set_video_loop_settings(LoopSettings { loop_count, auto_start, natural_motion })
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_performance_metrics() -> Result<PerformanceMetrics, String> {
    video_processor::get_performance_metrics()
        .await
        .map_err(|e| e.to_string())
}

// New efficient streaming workflow command
#[tauri::command]
async fn stream_upload_and_load_video(filename: String, file_data: Vec<u8>) -> Result<VideoInfo, String> {
    println!("stream_upload_and_load_video called with filename: {}, data_size: {}", filename, file_data.len());
    
    if !video_upload::is_supported_video_format(&filename) {
        println!("Unsupported video format: {}", filename);
        return Err("Unsupported video format".to_string());
    }
    
    println!("Video format is supported, proceeding with upload...");
    
    // Upload the file using streaming (no base64 conversion)
    let file_path = video_upload::upload_complete_file_stream(filename.clone(), file_data)
        .map_err(|e| {
            println!("Streaming upload failed: {}", e);
            format!("Streaming upload failed: {}", e)
        })?;
    
    println!("File uploaded successfully to: {}", file_path);
    
    // Load the video with original filename for proper format detection
    let video_info = video_processor::load_video_file_with_original_name(file_path, filename)
        .await
        .map_err(|e| {
            println!("Video loading failed: {}", e);
            format!("Video loading failed: {}", e)
        })?;
    
    println!("Video loaded successfully: {:?}", video_info);
    remote::stream::commands::sweep_unused_phone_videos().await;
    
    Ok(video_info)
}

// Combined workflow command for uploading and loading a video (legacy - base64 based)
#[tauri::command]
async fn upload_and_load_video(filename: String, file_data: String) -> Result<VideoInfo, String> {
    if !video_upload::is_supported_video_format(&filename) {
        return Err("Unsupported video format".to_string());
    }
    
    // Upload the file using legacy base64 method
    #[allow(deprecated)]
    let file_path = video_upload::upload_complete_file(filename.clone(), file_data)
        .map_err(|e| format!("Upload failed: {}", e))?;
    
    // Load the video
    let video_info = video_processor::load_video_file(file_path)
        .await
        .map_err(|e| format!("Video loading failed: {}", e))?;
    remote::stream::commands::sweep_unused_phone_videos().await;
    
    Ok(video_info)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // Must be the first plugin (its docs). A second launch — e.g. the user clicking the
        // desktop shortcut while the app waits in the tray — focuses this instance instead.
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            if !argv.iter().any(|a| a == tray::HIDDEN_FLAG) {
                tray::show_main_window(app);
            }
        }))
        // "Start at login" for the phone remote; launches with --hidden so only the tray shows.
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec![tray::HIDDEN_FLAG]),
        ))
        .plugin(tauri_plugin_opener::init())
        .invoke_handler({
            #[cfg(target_os = "windows")]
            {
                tauri::generate_handler![
                    // Virtual Camera
                    start_virtual_camera,
                    stop_virtual_camera,
                    get_virtual_camera_status,
                    set_output_resolution,
                    list_video_devices,
                    // Windows Softcam Management
                    ensure_softcam_registered,
                    // New Streaming Upload Commands
                    start_stream_upload,
                    upload_chunk_stream,
                    // Video Processing
                    load_video_file,
                    start_video_stream,
                    pause_video_stream,
                    stop_video_stream,
                    get_video_stream_status,
                    set_video_loop_settings,
                    get_performance_metrics,
                    video_processor::get_video_frame_batch,
                    // Combined workflow commands
                    stream_upload_and_load_video, // New efficient streaming command
                    upload_and_load_video,        // Legacy base64 command
                    camera_capture::start_camera_preview,
                    camera_capture::stop_camera_preview,
                    camera_capture::start_camera_recording,
                    camera_capture::stop_camera_recording,
                    camera_capture::get_camera_preview_frame,
                    camera_capture::get_recorded_video_base64,
                    installer_language::installer_language,
                    // Phone remote + tray
                    remote::remote_get_state,
                    remote::remote_link,
                    remote::remote_unlink,
                    remote::remote_take_pending_command,
                    remote::remote_ack_command,
                    remote::remote_set_autostart,
                    remote::remote_get_autostart,
                    // Phone camera stream
                    remote::stream::commands::remote_stream_status,
                    remote::stream::commands::remote_stream_accept,
                    remote::stream::commands::remote_stream_reject,
                    remote::stream::commands::remote_stream_stop,
                    remote::stream::commands::remote_stream_set_auto_approve,
                    tray::get_startup_mode,
                    tray::set_tray_labels,
                    // Auto-join (CamLooper-driven browser)
                    meeting::meeting_browser_info,
                    meeting::meeting_open,
                    meeting::meeting_open_profile,
                ]
            }
            #[cfg(not(target_os = "windows"))]
            {
                tauri::generate_handler![
                    // Virtual Camera
                    start_virtual_camera,
                    stop_virtual_camera,
                    get_virtual_camera_status,
                    set_output_resolution,
                    list_video_devices,
                    // Linux v4l2loopback module management
                    ensure_v4l2loopback,
                    // macOS Camera Extension approval gate
                    ensure_macos_camera_extension,
                    macos_camera_extension_approved,
                    open_macos_extension_settings,
                    // New Streaming Upload Commands
                    start_stream_upload,
                    upload_chunk_stream,
                    // Video Processing
                    load_video_file,
                    start_video_stream,
                    pause_video_stream,
                    stop_video_stream,
                    get_video_stream_status,
                    set_video_loop_settings,
                    get_performance_metrics,
                    video_processor::get_video_frame_batch,
                    // Combined workflow commands
                    stream_upload_and_load_video, // New efficient streaming command
                    upload_and_load_video,        // Legacy base64 command
                    camera_capture::start_camera_preview,
                    camera_capture::stop_camera_preview,
                    camera_capture::start_camera_recording,
                    camera_capture::stop_camera_recording,
                    camera_capture::get_camera_preview_frame,
                    camera_capture::get_recorded_video_base64,
                    installer_language::installer_language,
                    // Phone remote + tray
                    remote::remote_get_state,
                    remote::remote_link,
                    remote::remote_unlink,
                    remote::remote_take_pending_command,
                    remote::remote_ack_command,
                    remote::remote_set_autostart,
                    remote::remote_get_autostart,
                    // Phone camera stream
                    remote::stream::commands::remote_stream_status,
                    remote::stream::commands::remote_stream_accept,
                    remote::stream::commands::remote_stream_reject,
                    remote::stream::commands::remote_stream_stop,
                    remote::stream::commands::remote_stream_set_auto_approve,
                    tray::get_startup_mode,
                    tray::set_tray_labels,
                    // Auto-join (CamLooper-driven browser)
                    meeting::meeting_browser_info,
                    meeting::meeting_open,
                    meeting::meeting_open_profile,
                ]
            }
        })
        // While a phone is linked, closing the window hides to the tray so the phone can
        // still reach this computer. Unlinked, close quits as before.
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                // Closing the window on a phone's "may I stream?" dialog is a "no".
                remote::stream::commands::decline_pending_request();
                if remote::is_linked() {
                    api.prevent_close();
                    let _ = window.hide();
                    let _ = window.emit("app://hidden", ());
                }
            }
        })
        .setup(|app| {
            // Initialize video processor with app handle for push-based frame streaming
            let app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                video_processor::init_video_processor(app_handle).await;
            });

            // Phone remote: loads remote.json and parks (no network) unless a phone is linked.
            // Then the tray, which also decides whether the (hidden-by-default) window shows.
            remote::init(app.handle().clone());
            meeting::init(app.handle().clone());
            // Linux: keep "CamLooper Virtual Camera" listed in browsers and Zoom while the
            // app runs, also when no loop plays (see idle_feed.rs). Never prompts.
            #[cfg(target_os = "linux")]
            idle_feed::start();
            // The window starts hidden; if there is no tray (e.g. Linux without AppIndicator)
            // show it instead of aborting or leaving the app invisible.
            if let Err(e) = tray::init(app) {
                eprintln!("tray: could not create tray icon, showing window instead: {e}");
                tray::show_main_window(app.handle());
            }
            
            // The softcam DirectShow driver is now bundled with the app and registered
            // by the installer (or on first use via `ensure_softcam_registered`), so there
            // is no startup download/registration to do.

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app, _event| {
            // Quitting (tray, app menu, last window closed) while a phone streams or waits
            // for an answer: stop or decline first, so the phone is told. `tray::quit_app`
            // exits for real once that is done.
            if let tauri::RunEvent::ExitRequested { api, .. } = &_event {
                if tray::defer_exit_for_phone_stream(_app) {
                    api.prevent_exit();
                }
            }
            // Videos received from the phone do not outlive the run.
            if let tauri::RunEvent::Exit = &_event {
                remote::stream::commands::sweep_phone_videos_for_exit();
            }
            // macOS: clicking the Dock icon while the window is hidden brings it back.
            // (`Reopen` only exists on macOS.)
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = _event {
                tray::show_main_window(_app);
            }
        });
}
