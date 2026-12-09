//! Thin native client for lucidd's authenticated image API.
//! No model/runtime execution, pinning or scheduling in Desktop. Validate
//! returned image bytes before handing them to the WebView or export dialog.
//! The OS reference picker and explicit PNG export remain presentation work.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use tokio::sync::oneshot;
const MAX_IMAGE: u64 = 16 * 1024 * 1024;
const MAX_EVENT_BYTES: usize = (MAX_IMAGE as usize).div_ceil(3) * 4 + 8192;
const PNG_PREFIX: &str = "data:image/png;base64,";
const MAX_PNG_BASE64: usize = (MAX_IMAGE as usize).div_ceil(3) * 4;
const IMAGE_JOB_BUSY: &str = "An image job is already running";
const RUNTIME_PROVISIONING_ERROR: &str = "Arbitrary executable provisioning is prohibited. Only the consent-gated pinned managed image runtime is installable here; helpers require an existing owner-private operator-pinned developer configuration.";
fn available(window: &tauri::WebviewWindow) -> Result<(), String> {
    require_main_window(window)?;
    if configured_tor_socks5_proxy()
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return Err("LUMEN is not yet qualified for Tor mode".into());
    }
    Ok(())
}
#[tauri::command]
pub(crate) async fn lumen_status(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<serde_json::Value, String> {
    available(&window)?;
    ctrl.api_get(&app, "/api/lucid/images")
        .await
        .map_err(|e| e.to_string())
}
async fn update(
    window: &tauri::WebviewWindow,
    app: &AppHandle,
    ctrl: &AppController,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    available(window)?;
    ctrl.api_post(app, "/api/lucid/images", payload, Duration::from_secs(300))
        .await
        .map_err(|e| e.to_string())
}
#[tauri::command]
pub(crate) async fn lumen_configure_runtime(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    confirm_permission: bool,
) -> Result<serde_json::Value, String> {
    available(&window)?;
    if !confirm_permission {
        return Err("Explicit permission is required to install the managed image runtime".into());
    }
    if cfg!(windows) {
        return Err(
            "Managed image runtime is disabled pending Windows owner-private ACL qualification"
                .into(),
        );
    }
    let dialog_app = app.clone();
    let confirmed = tokio::task::spawn_blocking(move || {
        use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
        dialog_app.dialog()
            .message("Download and install the pinned stable-diffusion.cpp runtime from GitHub? LUCID will verify the archive and all installed runtime files before enabling local image generation. This uses clearnet HTTPS.")
            .title("Install managed image runtime")
            .kind(MessageDialogKind::Warning)
            .buttons(MessageDialogButtons::OkCancelCustom("Install".into(), "Cancel".into()))
            .blocking_show()
    }).await.map_err(|_| "Native runtime confirmation failed".to_string())?;
    if !confirmed {
        return Err("Image runtime installation cancelled".into());
    }
    update(
        &window,
        &app,
        &ctrl,
        serde_json::json!({
            "action": "install_managed_runtime",
            "confirm_permission": true,
        }),
    )
    .await
}
#[tauri::command]
pub(crate) async fn lumen_set_budget(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    max_vram_gib: u32,
) -> Result<serde_json::Value, String> {
    update(
        &window,
        &app,
        &ctrl,
        serde_json::json!({"action":"budget","max_vram_gib":max_vram_gib}),
    )
    .await
}
#[tauri::command]
pub(crate) async fn lumen_import_model(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    model: serde_json::Value,
) -> Result<serde_json::Value, String> {
    available(&window)?;
    let intent = model_import_intent(model).map_err(|_| {
        "Only model alias and profile are accepted; choose files in the native picker"
    })?;
    let picker_app = app.clone();
    let selection = tokio::task::spawn_blocking(move || select_model(&picker_app, intent))
        .await
        .map_err(|_| "Model selection failed")?
        .map_err(|e| e.to_string())?;
    let selection_id = uuid::Uuid::new_v4();
    // The authenticated HTTP caller receives only a one-use identifier, never
    // the selected paths. The daemon reads the owner-private selection file.
    let _grant = create_model_selection(&ctrl.state_dir, selection_id, &selection)
        .map_err(|_| "Could not create private model selection")?;
    update(
        &window,
        &app,
        &ctrl,
        serde_json::json!({"action":"import","selection_id":selection_id.to_string()}),
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelImportIntent {
    #[serde(default)]
    alias: Option<String>,
    profile: String,
}

fn sanitize_derived_alias(raw: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(80));
    let mut prev_dash = false;
    for ch in raw.chars() {
        if out.len() >= 80 {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '.' || c == '_');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn derive_model_alias_from_path(weights: &Path, profile: &str) -> String {
    let stem = weights
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(profile);
    sanitize_derived_alias(stem, profile)
}

fn model_import_intent(value: serde_json::Value) -> Result<ModelImportIntent> {
    let mut intent: ModelImportIntent = serde_json::from_value(value)?;
    if let Some(alias) = intent.alias.as_deref() {
        let trimmed = alias.trim();
        if trimmed.is_empty() {
            intent.alias = None;
        } else if trimmed.len() > 80
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            bail!("Invalid model alias");
        } else {
            intent.alias = Some(trimmed.to_string());
        }
    }
    if !matches!(
        intent.profile.as_str(),
        "sd15" | "flux3-klein" | "qwen-image-2.1-turbo"
    ) {
        bail!("Invalid model profile");
    }
    Ok(intent)
}

fn select_model(app: &AppHandle, intent: ModelImportIntent) -> Result<serde_json::Value> {
    use tauri_plugin_dialog::DialogExt;
    let pick = |title: &str| -> Result<PathBuf> {
        let path = app
            .dialog()
            .file()
            .set_title(title)
            .add_filter("Image model", &["safetensors", "gguf"])
            .blocking_pick_file()
            .context("Model selection cancelled")?
            .into_path()?;
        if !path.extension().is_some_and(|ext| {
            ext.eq_ignore_ascii_case("safetensors") || ext.eq_ignore_ascii_case("gguf")
        }) {
            bail!("Choose a SafeTensors or GGUF model file");
        }
        ensure_regular(&path)?;
        Ok(path)
    };
    let weights = pick("Choose diffusion weights")?;
    let resolved_alias = intent
        .alias
        .unwrap_or_else(|| derive_model_alias_from_path(&weights, &intent.profile));
    let (text_encoder, vae) = if intent.profile == "sd15" {
        (None, None)
    } else {
        (
            Some(pick("Choose text encoder")?),
            Some(pick("Choose VAE")?),
        )
    };
    Ok(
        serde_json::json!({"alias":resolved_alias,"profile":intent.profile,"weights":weights,"text_encoder":text_encoder,"vae":vae}),
    )
}

struct ModelSelectionFile(PathBuf);
impl Drop for ModelSelectionFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn create_model_selection(
    state: &Path,
    id: uuid::Uuid,
    selection: &serde_json::Value,
) -> Result<ModelSelectionFile> {
    let directory = fs::symlink_metadata(state)?;
    if !directory.is_dir() {
        bail!("Invalid private state directory");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if directory.mode() & 0o077 != 0 {
            bail!("State directory must be private");
        }
    }
    let bytes = serde_json::to_vec(selection)?;
    if bytes.len() > 32 * 1024 {
        bail!("Model selection is too large");
    }
    let path = state.join(format!("lumen-selection-{}.json", id.simple()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    let grant = ModelSelectionFile(path);
    file.write_all(&bytes)?;
    file.sync_all()?;
    Ok(grant)
}
#[tauri::command]
pub(crate) async fn lumen_remove_model(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    alias: String,
) -> Result<serde_json::Value, String> {
    update(
        &window,
        &app,
        &ctrl,
        serde_json::json!({"action":"remove","alias":alias}),
    )
    .await
}

#[tauri::command]
pub(crate) async fn lumen_download_model(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    id: String,
) -> Result<serde_json::Value, String> {
    if !matches!(id.as_str(), "sd15" | "flux3-klein" | "qwen-image-2.1-turbo") {
        return Err("Unknown curated image model".into());
    }
    update(
        &window,
        &app,
        &ctrl,
        serde_json::json!({"action":"download_curated","id":id,"confirm_permission":true}),
    )
    .await
}

#[tauri::command]
pub(crate) async fn lumen_cancel_download(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<serde_json::Value, String> {
    update(
        &window,
        &app,
        &ctrl,
        serde_json::json!({"action":"cancel_download"}),
    )
    .await
}

#[tauri::command]
pub(crate) async fn lumen_configure_helper(
    window: tauri::WebviewWindow,
    runtime: PathBuf,
    device: String,
) -> Result<serde_json::Value, String> {
    available(&window)?;
    drop((runtime, device));
    Err(RUNTIME_PROVISIONING_ERROR.into())
}
#[tauri::command]
pub(crate) async fn lumen_share_images(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    enabled: bool,
) -> Result<serde_json::Value, String> {
    update(
        &window,
        &app,
        &ctrl,
        serde_json::json!({"action":"share","enabled":enabled}),
    )
    .await
}
fn ensure_regular(path: &Path) -> Result<()> {
    if !path.is_absolute() || !fs::symlink_metadata(path)?.is_file() {
        bail!("Choose an absolute regular file");
    }
    Ok(())
}
fn png_dimensions(bytes: &[u8], max_dimension: u32) -> Result<(u32, u32)> {
    if bytes.len() as u64 > MAX_IMAGE {
        bail!("PNG is too large");
    }
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_limits(png::Limits {
        bytes: 32 * 1024 * 1024,
    });
    let mut reader = decoder.read_info()?;
    let (w, h) = reader.info().size();
    if !(1..=max_dimension).contains(&w)
        || !(1..=max_dimension).contains(&h)
        || reader.info().animation_control.is_some()
    {
        bail!("Choose a single PNG within the image dimension limit");
    }
    let mut pixels = vec![
        0;
        reader
            .output_buffer_size()
            .context("Invalid PNG dimensions")?
    ];
    reader.next_frame(&mut pixels)?;
    reader.finish()?;
    Ok((w, h))
}

fn png_payload(data_url: &str) -> Result<&str> {
    let data = data_url
        .strip_prefix(PNG_PREFIX)
        .context("Invalid PNG data URL")?;
    if data.is_empty() || data.len() > MAX_PNG_BASE64 {
        bail!("Invalid PNG data size");
    }
    Ok(data)
}

fn verified_png(data_url: &str, cid: &str) -> Result<(Vec<u8>, (u32, u32))> {
    let bytes = STANDARD.decode(png_payload(data_url)?)?;
    if cid.len() != 64 || hex::encode(Sha256::digest(&bytes)) != cid {
        bail!("PNG integrity mismatch");
    }
    let dimensions = png_dimensions(&bytes, 1024)?;
    Ok((bytes, dimensions))
}

fn validate_result(event: &serde_json::Value, request: &serde_json::Value) -> Result<()> {
    let (_, (width, height)) = verified_png(
        event["data_url"].as_str().context("Missing PNG data")?,
        event["cid"].as_str().context("Missing PNG CID")?,
    )?;
    let model = event["model"].as_str().context("Missing image model")?;
    let seed = event["seed"].as_u64().context("Missing image seed")?;
    let route = event["route"].as_str().context("Missing image route")?;
    if event["width"].as_u64() != Some(u64::from(width))
        || event["height"].as_u64() != Some(u64::from(height))
        || request["width"] != event["width"]
        || request["height"] != event["height"]
        || request["model"].as_str() != Some(model)
        || request["seed"].as_u64() != Some(seed)
        || event["duration_ms"].as_u64().is_none()
        || !matches!(route, "local" | "distributed")
        || matches!(request["execution"].as_str(), Some("local" | "distributed"))
            && request["execution"].as_str() != Some(route)
    {
        bail!("Image result does not match the request");
    }
    if route == "distributed" {
        let counts = event["block_counts"]
            .as_array()
            .context("Missing block assignments")?;
        let plan = event["plan_sha256"]
            .as_str()
            .context("Missing image plan")?;
        if !(2..=9).contains(&counts.len())
            || !counts
                .iter()
                .all(|count| count.as_u64().is_some_and(|n| (1..=128).contains(&n)))
            || plan.len() != 64
            || !plan
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            bail!("Invalid image placement metadata");
        }
    } else if !event["block_counts"].is_null() || !event["plan_sha256"].is_null() {
        bail!("Unexpected local image placement metadata");
    }
    Ok(())
}

#[tauri::command]
pub(crate) async fn lumen_pick_reference(
    window: tauri::WebviewWindow,
    app: AppHandle,
) -> Result<Option<String>, String> {
    available(&window)?;
    tokio::task::spawn_blocking(move || {
        use tauri_plugin_dialog::DialogExt;
        let Some(path) = app
            .dialog()
            .file()
            .add_filter("PNG image", &["png"])
            .blocking_pick_file()
        else {
            return Ok(None);
        };
        let path = path.into_path()?;
        ensure_regular(&path)?;
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_IMAGE + 1)
            .read_to_end(&mut bytes)?;
        png_dimensions(&bytes, 2048)?;
        Ok::<_, anyhow::Error>(Some(format!(
            "data:image/png;base64,{}",
            STANDARD.encode(bytes)
        )))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) async fn lumen_export_png(
    window: tauri::WebviewWindow,
    app: AppHandle,
    cid: String,
    data_url: String,
) -> Result<bool, String> {
    available(&window)?;
    tokio::task::spawn_blocking(move || {
        use tauri_plugin_dialog::DialogExt;
        let (bytes, _) = verified_png(&data_url, &cid)?;
        let Some(path) = app
            .dialog()
            .file()
            .add_filter("PNG image", &["png"])
            .set_file_name(format!("lumen-{}.png", &cid[..12]))
            .blocking_save_file()
        else {
            return Ok(false);
        };
        // Never overwrite an existing file from a WebView request.
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(path.into_path()?)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok::<_, anyhow::Error>(true)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

pub(crate) type JobSlot = std::sync::Mutex<Option<(String, Option<oneshot::Sender<()>>)>>;
pub(crate) struct JobGuard<'a>(&'a JobSlot);
impl Drop for JobGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = None;
        }
    }
}
pub(crate) fn reserve<'a>(
    slot: &'a JobSlot,
    id: String,
    busy: &'static str,
) -> Result<(JobGuard<'a>, oneshot::Receiver<()>)> {
    let mut active = slot.lock().map_err(|_| anyhow!("Job lock unavailable"))?;
    if active.is_some() {
        bail!("{busy}");
    }
    let (tx, rx) = oneshot::channel();
    *active = Some((id, Some(tx)));
    Ok((JobGuard(slot), rx))
}
pub(crate) async fn stop_on_exit(slot: &JobSlot) {
    if let Ok(mut active) = slot.lock() {
        if let Some((_, tx)) = active.as_mut() {
            if let Some(tx) = tx.take() {
                let _ = tx.send(());
            }
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(25), async {
        while slot
            .lock()
            .map(|active| active.is_some())
            .unwrap_or_default()
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
}

#[tauri::command]
pub(crate) fn lumen_cancel(
    window: tauri::WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    request_id: String,
) -> Result<(), String> {
    require_main_window(&window)?;
    cancel_request(&ctrl.lumen_job, &request_id)
}

pub(crate) fn cancel_request(slot: &JobSlot, request_id: &str) -> Result<(), String> {
    let mut active = slot.lock().map_err(|_| "Job lock unavailable")?;
    if let Some((id, tx)) = active.as_mut() {
        if id == request_id {
            if let Some(tx) = tx.take() {
                let _ = tx.send(());
            }
        }
    }
    Ok(())
}

#[tauri::command]
pub(crate) async fn lumen_generate(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    request: serde_json::Value,
) -> Result<serde_json::Value, String> {
    available(&window)?;
    let request_id = request
        .get("request_id")
        .and_then(|v| v.as_str())
        .ok_or("Missing request ID")?
        .to_owned();
    uuid::Uuid::parse_str(&request_id).map_err(|_| "Invalid request ID")?;
    if let Some(reference) = request
        .get("reference_data_url")
        .filter(|value| !value.is_null())
    {
        png_payload(reference.as_str().ok_or("Invalid reference PNG data URL")?)
            .map_err(|_| "Invalid reference PNG data URL")?;
    }
    let (_guard, mut cancel) =
        reserve(&ctrl.lumen_job, request_id.clone(), IMAGE_JOB_BUSY).map_err(|e| e.to_string())?;
    // Notify the listener as soon as the cancellable reservation exists,
    // including while the engine is still starting.
    let _ = window.emit(
        "lucid://lumen-progress",
        serde_json::json!({
            "request_id": request_id, "fraction": null, "message": "Preparing image engine"
        }),
    );
    let (port, token) = ctrl.ensure_started(&app).await.map_err(|e| e.to_string())?;
    if !matches!(cancel.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
        return Err("Image generation cancelled".into());
    }
    let send = ctrl
        .http
        .post(format!("http://127.0.0.1:{port}/api/lucid/images/generate"))
        .bearer_auth(token)
        .timeout(Duration::from_secs(900))
        .json(&request)
        .send();
    let mut response = tokio::select! {
        biased;
        _ = &mut cancel => return Err("Image generation cancelled".into()),
        response = send => response.map_err(|e| e.to_string())?,
    };
    if !response.status().is_success() {
        let value: serde_json::Value = tokio::select! {
            biased;
            _ = &mut cancel => return Err("Image generation cancelled".into()),
            value = response.json() => value.unwrap_or_default(),
        };
        return Err(value["error"]
            .as_str()
            .unwrap_or("Image engine refused the request")
            .into());
    }
    let mut line = Vec::new();
    let mut result = None;
    loop {
        let chunk = tokio::select! {
            biased;
            _ = &mut cancel => return Err("Image generation cancelled".into()),
            chunk = response.chunk() => chunk.map_err(|e| e.to_string())?,
        };
        let Some(chunk) = chunk else {
            break;
        };
        for byte in chunk {
            if byte != b'\n' {
                if line.len() >= MAX_EVENT_BYTES {
                    return Err("Image event exceeds size limit".into());
                }
                line.push(byte);
                continue;
            }
            if line.is_empty() {
                continue;
            }
            let mut event: serde_json::Value =
                serde_json::from_slice(&line).map_err(|_| "Invalid image engine response")?;
            line.clear();
            match event["type"].as_str() {
                Some("progress") if result.is_none() => {
                    event["request_id"] = serde_json::json!(request_id);
                    let _ = window.emit("lucid://lumen-progress", event);
                }
                Some("result") if result.is_none() => result = Some(event),
                Some("error") => {
                    return Err(event["message"]
                        .as_str()
                        .unwrap_or("Image generation failed")
                        .into())
                }
                _ => return Err("Unexpected image engine event".into()),
            }
        }
    }
    if !line.is_empty() {
        return Err("Incomplete image engine response".into());
    }
    let result = result.ok_or("Image engine did not return a verified result")?;
    let verify =
        tokio::task::spawn_blocking(move || validate_result(&result, &request).map(|_| result));
    tokio::select! {
        biased;
        _ = &mut cancel => Err("Image generation cancelled".into()),
        checked = verify => checked.map_err(|_| "Image result validation failed".to_string())?
            .map_err(|_| "Image result integrity or metadata validation failed".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_import_ipc_accepts_intent_but_not_paths() {
        assert!(model_import_intent(serde_json::json!({"alias":"model","profile":"sd15"})).is_ok());
        assert!(model_import_intent(serde_json::json!({"profile":"flux3-klein"})).is_ok());
        assert!(model_import_intent(serde_json::json!({"alias":"model","profile":"sd15","weights":"/not-selected/model.safetensors"})).is_err());
        assert!(
            model_import_intent(serde_json::json!({"alias":"model","profile":"unknown"})).is_err()
        );
        assert_eq!(
            derive_model_alias_from_path(
                Path::new("/tmp/Flux 3 Klein (Q4).safetensors"),
                "flux3-klein"
            ),
            "Flux-3-Klein-Q4"
        );
    }

    #[test]
    fn native_model_selection_is_exclusive_and_removed_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        ensure_private_dir(dir.path()).unwrap();
        let id = uuid::Uuid::new_v4();
        let selection = serde_json::json!({"alias":"model","profile":"sd15","weights":"/operator-selected/model.safetensors"});
        let grant = create_model_selection(dir.path(), id, &selection).unwrap();
        assert!(create_model_selection(dir.path(), id, &selection).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = fs::symlink_metadata(&grant.0).unwrap();
            assert_eq!(metadata.mode() & 0o777, 0o600);
            assert_eq!(metadata.nlink(), 1);
        }
        let path = grant.0.clone();
        drop(grant);
        assert!(!path.exists());
    }
    fn test_png() -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 64, 64);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[0; 64 * 64 * 3]).unwrap();
        }
        bytes
    }

    #[test]
    fn image_result_binds_png_hash_dimensions_and_request() {
        let bytes = test_png();
        let request = serde_json::json!({"model":"qwen","width":64,"height":64,"seed":42,"execution":"local"});
        let event = serde_json::json!({"type":"result","model":"qwen","width":64,"height":64,"seed":42,
            "duration_ms":123,"route":"local","cid":hex::encode(Sha256::digest(&bytes)),
            "data_url":format!("{PNG_PREFIX}{}",STANDARD.encode(&bytes))});
        assert!(validate_result(&event, &request).is_ok());
        for (key, value) in [
            ("cid", serde_json::json!("0".repeat(64))),
            ("width", serde_json::json!(128)),
            ("seed", serde_json::json!(43)),
            ("model", serde_json::json!("other")),
            ("route", serde_json::json!("distributed")),
            ("data_url", serde_json::json!("not a PNG")),
        ] {
            let mut changed = event.clone();
            changed[key] = value;
            assert!(validate_result(&changed, &request).is_err(), "{key}");
        }
    }

    #[test]
    fn png_validation_requires_full_decodable_image() {
        let bytes = test_png();
        assert_eq!(png_dimensions(&bytes, 64).unwrap(), (64, 64));
        assert!(png_dimensions(&bytes, 32).is_err());
        assert!(png_payload(PNG_PREFIX).is_err());
        let truncated = &bytes[..8];
        let url = format!("{PNG_PREFIX}{}", STANDARD.encode(truncated));
        assert!(verified_png(&url, &hex::encode(Sha256::digest(truncated))).is_err());
    }
    #[test]
    fn reservation_releases_on_drop_and_refuses_overlap() {
        let slot = JobSlot::default();
        let (guard, _) = reserve(&slot, "a".into(), IMAGE_JOB_BUSY).unwrap();
        let Err(busy) = reserve(&slot, "b".into(), IMAGE_JOB_BUSY) else {
            panic!("overlapping reservation accepted");
        };
        assert_eq!(busy.to_string(), IMAGE_JOB_BUSY);
        drop(guard);
        assert!(reserve(&slot, "b".into(), IMAGE_JOB_BUSY).is_ok());
    }

    #[test]
    fn cancellation_targets_only_the_reserved_job_and_is_idempotent() {
        let slot = JobSlot::default();
        let (guard, mut cancelled) = reserve(&slot, "first".into(), IMAGE_JOB_BUSY).unwrap();
        cancel_request(&slot, "other").unwrap();
        assert!(matches!(
            cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        cancel_request(&slot, "first").unwrap();
        cancel_request(&slot, "first").unwrap();
        assert_eq!(cancelled.try_recv(), Ok(()));
        assert!(reserve(&slot, "next".into(), IMAGE_JOB_BUSY).is_err());
        drop(guard);
        let (_guard, mut next) = reserve(&slot, "next".into(), IMAGE_JOB_BUSY).unwrap();
        cancel_request(&slot, "first").unwrap();
        assert!(matches!(
            next.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }
}
