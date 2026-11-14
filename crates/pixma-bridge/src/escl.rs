use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use tokio::sync::{watch, Mutex};
use uuid::Uuid;

use pixma_protocol::scanner::session;

use crate::translate;

/// Shared daemon state.
#[derive(Clone)]
pub struct AppState {
    pub uuid: String,
    pub printer_ip: IpAddr,
    pub scanning: Arc<AtomicBool>,
    pub active_job_id: Arc<Mutex<Option<String>>>,
    /// Completed scan data keyed by job ID.
    pub jobs: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    /// Notifies waiters when a scan completes.
    pub scan_done: watch::Receiver<()>,
    pub scan_done_tx: Arc<watch::Sender<()>>,
}

/// AirScanScanner abandons an eSCL request after 60s and then refuses new
/// sessions with "device already opened" (-9914), so a slow scan must answer
/// 503 + Retry-After well before that instead of holding NextDocument open.
const NEXT_DOCUMENT_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(20);
const NEXT_DOCUMENT_RETRY_AFTER_SECS: u64 = 2;

const SCANNER_CAPABILITIES: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<scan:ScannerCapabilities xmlns:scan="http://schemas.hp.com/imaging/escl/2011/05/03"
                          xmlns:pwg="http://www.pwg.org/schemas/2010/12/sm">
  <pwg:Version>2.0</pwg:Version>
  <pwg:MakeAndModel>Canon G3010 series</pwg:MakeAndModel>
  <scan:UUID>{uuid}</scan:UUID>
  <scan:Platen>
    <scan:PlatenInputCaps>
      <scan:MinWidth>0</scan:MinWidth>
      <scan:MinHeight>0</scan:MinHeight>
      <scan:MaxWidth>2550</scan:MaxWidth>
      <scan:MaxHeight>3508</scan:MaxHeight>
      <scan:MaxPhysicalWidth>2550</scan:MaxPhysicalWidth>
      <scan:MaxPhysicalHeight>3508</scan:MaxPhysicalHeight>
      <scan:MaxScanRegions>1</scan:MaxScanRegions>
      <scan:SettingProfiles>
        <scan:SettingProfile>
          <scan:ColorModes>
            <scan:ColorMode>RGB24</scan:ColorMode>
            <scan:ColorMode>Grayscale8</scan:ColorMode>
          </scan:ColorModes>
          <scan:DocumentFormats>
            <pwg:DocumentFormat>image/jpeg</pwg:DocumentFormat>
          </scan:DocumentFormats>
          <scan:SupportedResolutions>
            <scan:DiscreteResolutions>
              <scan:DiscreteResolution><scan:XResolution>75</scan:XResolution><scan:YResolution>75</scan:YResolution></scan:DiscreteResolution>
              <scan:DiscreteResolution><scan:XResolution>150</scan:XResolution><scan:YResolution>150</scan:YResolution></scan:DiscreteResolution>
              <scan:DiscreteResolution><scan:XResolution>300</scan:XResolution><scan:YResolution>300</scan:YResolution></scan:DiscreteResolution>
              <scan:DiscreteResolution><scan:XResolution>600</scan:XResolution><scan:YResolution>600</scan:YResolution></scan:DiscreteResolution>
            </scan:DiscreteResolutions>
          </scan:SupportedResolutions>
        </scan:SettingProfile>
      </scan:SettingProfiles>
      <scan:SupportedIntents>
        <scan:SupportedIntent>Preview</scan:SupportedIntent>
        <scan:SupportedIntent>TextAndGraphic</scan:SupportedIntent>
        <scan:SupportedIntent>Photo</scan:SupportedIntent>
      </scan:SupportedIntents>
    </scan:PlatenInputCaps>
  </scan:Platen>
</scan:ScannerCapabilities>"#;

fn scanner_status_xml(state: &str, job_id: Option<&str>) -> String {
    let jobs_xml = match (state, job_id) {
        ("Processing", Some(id)) => format!(
            r#"
  <scan:Jobs>
    <scan:JobInfo>
      <pwg:JobUri>/eSCL/ScanJobs/{id}</pwg:JobUri>
      <pwg:JobUuid>{id}</pwg:JobUuid>
      <scan:Age>0</scan:Age>
      <pwg:JobState>Processing</pwg:JobState>
      <pwg:ImagesCompleted>0</pwg:ImagesCompleted>
    </scan:JobInfo>
  </scan:Jobs>"#
        ),
        _ => String::new(),
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<scan:ScannerStatus xmlns:scan="http://schemas.hp.com/imaging/escl/2011/05/03"
                    xmlns:pwg="http://www.pwg.org/schemas/2010/12/sm">
  <pwg:Version>2.0</pwg:Version>
  <pwg:State>{state}</pwg:State>{jobs_xml}
</scan:ScannerStatus>"#
    )
}

fn xml_response(body: String) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/xml; charset=UTF-8")],
        body,
    )
        .into_response()
}

pub async fn get_capabilities(State(state): State<AppState>) -> Response {
    eprintln!("[escl] GET /eSCL/ScannerCapabilities");
    let xml = SCANNER_CAPABILITIES.replace("{uuid}", &state.uuid);
    xml_response(xml)
}

pub async fn get_status(State(state): State<AppState>) -> Response {
    let scanning = state.scanning.load(std::sync::atomic::Ordering::Relaxed);
    let status = if scanning { "Processing" } else { "Idle" };
    let job_id = state.active_job_id.lock().await.clone();
    eprintln!("[escl] GET /eSCL/ScannerStatus -> {status}");
    xml_response(scanner_status_xml(status, job_id.as_deref()))
}

pub async fn create_scan_job(
    State(state): State<AppState>,
    body: axum::body::Bytes,
) -> Response {
    let settings = translate::parse_scan_settings(&body);
    let params = settings.to_scan_params();

    if state
        .scanning
        .swap(true, std::sync::atomic::Ordering::AcqRel)
    {
        eprintln!("[escl] POST /eSCL/ScanJobs -> refused, a scan is already running");
        return scanner_busy_response();
    }

    let job_id = Uuid::new_v4().to_string();
    eprintln!(
        "[escl] POST /eSCL/ScanJobs -> {}dpi {:?} {}x{} -> job {job_id}",
        settings.x_resolution, settings.color_mode, settings.width, settings.height
    );
    *state.active_job_id.lock().await = Some(job_id.clone());

    let job_id_clone = job_id.clone();
    let state_clone = state.clone();

    tokio::spawn(async move {
        match session::scan(state_clone.printer_ip, &params).await {
            Ok(result) => {
                eprintln!("[escl] scan complete, {} bytes", result.data.len());
                state_clone
                    .jobs
                    .lock()
                    .await
                    .insert(job_id_clone, result.data);
            }
            Err(e) => {
                eprintln!("[escl] scan failed: {e}");
            }
        }
        state_clone
            .scanning
            .store(false, std::sync::atomic::Ordering::Relaxed);
        *state_clone.active_job_id.lock().await = None;
        // Wake up anyone waiting for scan data
        let _ = state_clone.scan_done_tx.send(());
    });

    (
        StatusCode::CREATED,
        [(header::LOCATION, format!("/eSCL/ScanJobs/{job_id}"))],
        "",
    )
        .into_response()
}

pub async fn get_next_document(
    State(state): State<AppState>,
    Path(job_id): Path<String>,
) -> Response {
    eprintln!("[escl] GET /eSCL/ScanJobs/{job_id}/NextDocument");

    let mut scan_done = state.scan_done.clone();
    scan_done.borrow_and_update();

    if state.scanning.load(std::sync::atomic::Ordering::Relaxed) {
        eprintln!("[escl] waiting for scan to complete...");
        if tokio::time::timeout(NEXT_DOCUMENT_MAX_WAIT, scan_done.changed())
            .await
            .is_err()
        {
            eprintln!("[escl] scan still running for job {job_id}, asking client to retry");
            return scanner_busy_response();
        }
    }

    if let Some(data) = state.jobs.lock().await.remove(&job_id) {
        eprintln!("[escl] returning {} bytes of JPEG data", data.len());
        return jpeg_response(data);
    }

    // No data — no more pages
    eprintln!("[escl] no more pages for job {job_id}");
    StatusCode::NOT_FOUND.into_response()
}

fn scanner_busy_response() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(
            header::RETRY_AFTER,
            NEXT_DOCUMENT_RETRY_AFTER_SECS.to_string(),
        )],
    )
        .into_response()
}

fn jpeg_response(data: Vec<u8>) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "image/jpeg")],
        Body::from(data),
    )
        .into_response()
}

pub async fn delete_scan_job(
    State(state): State<AppState>,
    Path(job_id): Path<String>,
) -> StatusCode {
    eprintln!("[escl] DELETE /eSCL/ScanJobs/{job_id}");
    state.jobs.lock().await.remove(&job_id);
    StatusCode::OK
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    const JOB: &str = "job-1";

    fn state(scanning: bool) -> AppState {
        let (tx, rx) = watch::channel(());
        AppState {
            uuid: "uuid".into(),
            printer_ip: "127.0.0.1".parse().unwrap(),
            scanning: Arc::new(AtomicBool::new(scanning)),
            active_job_id: Arc::new(Mutex::new(scanning.then(|| JOB.to_string()))),
            jobs: Arc::new(Mutex::new(HashMap::new())),
            scan_done: rx,
            scan_done_tx: Arc::new(tx),
        }
    }

    async fn finish_scan(state: &AppState, data: Option<Vec<u8>>) {
        if let Some(data) = data {
            state.jobs.lock().await.insert(JOB.to_string(), data);
        }
        state.scanning.store(false, Ordering::Relaxed);
        let _ = state.scan_done_tx.send(());
    }

    async fn next_document(state: &AppState) -> Response {
        get_next_document(State(state.clone()), Path(JOB.to_string())).await
    }

    #[tokio::test(start_paused = true)]
    async fn slow_scan_answers_busy_before_airscan_request_timeout() {
        let state = state(true);
        let started = tokio::time::Instant::now();

        let response = next_document(&state).await;

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(response.headers().contains_key(header::RETRY_AFTER));
        assert!(started.elapsed() < std::time::Duration::from_secs(60));
    }

    #[tokio::test(start_paused = true)]
    async fn scan_finishing_within_wait_returns_image() {
        let state = state(true);
        let finisher = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            finish_scan(&finisher, Some(vec![0xFF, 0xD8])).await;
        });

        let response = next_document(&state).await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/jpeg");
    }

    #[tokio::test(start_paused = true)]
    async fn busy_then_retry_after_scan_completes_returns_image() {
        let state = state(true);

        let first = next_document(&state).await;
        finish_scan(&state, Some(vec![0xFF, 0xD8])).await;
        let second = next_document(&state).await;

        assert_eq!(first.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(second.status(), StatusCode::OK);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_scan_reports_no_more_pages() {
        let state = state(true);
        let finisher = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            finish_scan(&finisher, None).await;
        });

        let response = next_document(&state).await;

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn new_scan_job_while_scanning_is_refused_as_busy() {
        let state = state(true);

        let response = create_scan_job(State(state.clone()), axum::body::Bytes::new()).await;

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(state.scanning.load(Ordering::Relaxed));
        assert_eq!(state.active_job_id.lock().await.as_deref(), Some(JOB));
    }

    #[tokio::test]
    async fn idle_without_data_reports_no_more_pages() {
        let response = next_document(&state(false)).await;

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
