// HTTP transport（首选）：POST /refine 收 content_list JSON，回 { items, provenance, report }。
// 消费方在解析 content_list.json 之前调一次。fail-open 在 refine() 内已兜；
// transport 层再兜一层（坏请求 → 400）。
//
// 进度：POST /refine/stream 同样收 RefineRequest，回 text/event-stream：
//   event: progress  data: { iterations, maxIterations, worklistRemaining, inputSuspects }  （每轮迭代一帧）
//   event: result    data: { items, provenance, report }                                      （收尾一帧，即非流式 /refine 的回包）
// 适配 Web 前端「清洗中」进度条；解析中（MinerU 真页码）走调用方自己的轮询接口。
//
// 跑：  mineru-refine-server   # 默认 127.0.0.1:8771（MINERU_REFINE_HOST / MINERU_REFINE_PORT 可改）
// 环境变量：
//   MINERU_REFINE_HOST                绑定地址（默认 127.0.0.1；跨机访问需显式设 0.0.0.0）
//   MINERU_REFINE_PORT                监听端口（默认 8771）
//   MINERU_REFINE_ALLOWED_IMAGE_ROOT  可选：限制 imageDir 必须落在该根目录之内
//   MINERU_REFINE_MAX_BODY_MB         可选：单次请求体上限 MiB（默认 64，范围 1..=1024）

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use futures::Stream;
use futures::channel::mpsc;
use mineru_refine::{MineruItem, ModelConfig, Progress, RefineOptions, RefineResult, refine};
use serde::Deserialize;
use serde_json::{Value, json};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::task::JoinHandle;

const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_MAX_BODY_MB: usize = 64;
const MAX_ALLOWED_BODY_MB: usize = 1024;

#[derive(Clone, Default)]
struct AppState {
    allowed_image_root: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RefineRequest {
    items: Vec<MineruItem>,
    sha256: Option<String>,
    max_iterations: Option<u64>,
    /// 并行裁决的疑点数（默认 8；1 = 严格串行；传 0 返回 400）。
    concurrency: Option<usize>,
    /// MinerU 产物目录路径（须与本服务共享文件系统）；提供则 split_table 启用视觉裁决。
    image_dir: Option<String>,
    /// OCR 字符混淆修正层（opt-in，默认关）。
    fix_ocr_confusion: Option<bool>,
    /// 混淆准入名单补充对：每项恰好 2 个不同字符（如 "0D"）。
    extra_confusion_pairs: Option<Vec<String>>,
    /// 重度乱码表的视觉重转写层（opt-in，默认关；需要 imageDir）。
    rewrite_garbled_tables: Option<bool>,
    /// 乱码表降级兜底（opt-in，默认关；纯机械）：仍判废且有图的表整项降级为 image。
    degrade_garbled_tables: Option<bool>,
    /// 多厂商模型配置（reasoning / vision）。
    model_config: Option<ModelConfig>,
}

/// 坏请求体的统一 400 回包（两个 handler 共用，避免状态码/文案各写一份漂移）。
fn bad_request(e: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": format!("请求体不合法: {e}") })),
    )
}

fn parse_max_body_bytes(raw: Option<&str>) -> usize {
    let mb = raw
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&v| v > 0)
        .map(|v| v.min(MAX_ALLOWED_BODY_MB))
        .unwrap_or(DEFAULT_MAX_BODY_MB);
    mb * 1024 * 1024
}

async fn validate_image_dir(
    image_dir: Option<&str>,
    allowed_root: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    let Some(raw) = image_dir else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("imageDir 不能为空字符串".into());
    }
    let Some(root) = allowed_root else {
        return Ok(Some(PathBuf::from(trimmed)));
    };
    let canon_root = tokio::fs::canonicalize(root)
        .await
        .map_err(|e| format!("MINERU_REFINE_ALLOWED_IMAGE_ROOT 不可访问: {e}"))?;
    let canon_dir = tokio::fs::canonicalize(trimmed)
        .await
        .map_err(|_| "imageDir 不存在或无权访问".to_string())?;
    let meta = tokio::fs::metadata(&canon_dir)
        .await
        .map_err(|_| "imageDir 不存在或无权访问".to_string())?;
    if !meta.is_dir() {
        return Err("imageDir 必须是目录".into());
    }
    if !canon_dir.starts_with(&canon_root) {
        return Err("imageDir 超出 MINERU_REFINE_ALLOWED_IMAGE_ROOT 允许范围".into());
    }
    Ok(Some(canon_dir))
}

/// RefineRequest → (items, RefineOptions)。progress 由调用处按需设置（流式才接线）。
async fn into_parts(
    req: RefineRequest,
    state: &AppState,
) -> Result<(Vec<MineruItem>, RefineOptions), String> {
    if matches!(req.concurrency, Some(0)) {
        return Err("concurrency 必须是正整数".into());
    }
    let image_dir = validate_image_dir(
        req.image_dir.as_deref(),
        state.allowed_image_root.as_deref(),
    )
    .await?;
    let opts = RefineOptions {
        sha256: req.sha256,
        max_iterations: req.max_iterations,
        concurrency: req.concurrency,
        image_dir,
        fix_ocr_confusion: req.fix_ocr_confusion.unwrap_or(false),
        extra_confusion_pairs: req.extra_confusion_pairs.unwrap_or_default(),
        rewrite_garbled_tables: req.rewrite_garbled_tables.unwrap_or(false),
        degrade_garbled_tables: req.degrade_garbled_tables.unwrap_or(false),
        model_config: req.model_config,
        ..RefineOptions::default()
    };
    Ok((req.items, opts))
}

/// SSE 断连取消守卫：客户端提前断开时 Axum drop 流，立即 abort 后台 `refine()` 任务避免继续烧 token。
struct CancelOnDropStream {
    rx: mpsc::UnboundedReceiver<Event>,
    task: JoinHandle<()>,
}

impl Stream for CancelOnDropStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.rx).poll_next(cx).map(|opt| opt.map(Ok))
    }
}

impl Drop for CancelOnDropStream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_refine(
    State(state): State<Arc<AppState>>,
    body: Result<Json<RefineRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let Json(req) = body.map_err(bad_request)?;
    let (items, opts) = into_parts(req, &state).await.map_err(bad_request)?;
    let result = refine(items, opts).await;
    Ok(Json(
        serde_json::to_value(result).expect("RefineResult 序列化不可能失败"),
    ))
}

/// 流式清洗：progress 帧逐轮推送，末尾一帧 result。坏请求仍回 400（非 SSE）。
async fn handle_refine_stream(
    State(state): State<Arc<AppState>>,
    body: Result<Json<RefineRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Json(req) = match body {
        Ok(j) => j,
        Err(e) => return bad_request(e).into_response(),
    };
    let (items, mut opts) = match into_parts(req, &state).await {
        Ok(parts) => parts,
        Err(e) => return bad_request(e).into_response(),
    };

    // 无界 channel：进度帧不可丢、不可阻塞清洗线程（unbounded_send 同步且不阻塞）。
    let (tx, rx) = mpsc::unbounded::<Event>();
    let tx_progress = tx.clone();
    opts.progress = Some(Arc::new(move |p: Progress| {
        let ev = Event::default()
            .event("progress")
            .json_data(&p)
            .expect("Progress 序列化不可能失败");
        let _ = tx_progress.unbounded_send(ev);
    }));

    // 清洗在独立任务上跑，收尾推一帧 result 再关闭流（tx drop → rx 终止）。
    // 若客户端提前断开，CancelOnDropStream::drop 会 abort 该任务。
    let task = tokio::spawn(async move {
        let result: RefineResult = refine(items, opts).await;
        let ev = Event::default()
            .event("result")
            .json_data(&result)
            .expect("RefineResult 序列化不可能失败");
        let _ = tx.unbounded_send(ev);
    });

    let stream = CancelOnDropStream { rx, task };
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn handle_health() -> Json<Value> {
    Json(json!({ "ok": true, "service": "mineru-refine" }))
}

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();
    let host = std::env::var("MINERU_REFINE_HOST")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_HOST.into());
    let port: u16 = std::env::var("MINERU_REFINE_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8771);
    let max_body_bytes =
        parse_max_body_bytes(std::env::var("MINERU_REFINE_MAX_BODY_MB").ok().as_deref());
    let allowed_image_root = std::env::var("MINERU_REFINE_ALLOWED_IMAGE_ROOT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|raw| {
            let canon = std::fs::canonicalize(&raw).unwrap_or_else(|e| {
                panic!("MINERU_REFINE_ALLOWED_IMAGE_ROOT={raw:?} 不可访问: {e}")
            });
            assert!(
                canon.is_dir(),
                "MINERU_REFINE_ALLOWED_IMAGE_ROOT={raw:?} 必须是已存在的目录"
            );
            canon
        });

    let state = Arc::new(AppState { allowed_image_root });
    let app = Router::new()
        .route("/refine", post(handle_refine))
        .route("/refine/stream", post(handle_refine_stream))
        .route("/health", get(handle_health))
        .layer(DefaultBodyLimit::max(max_body_bytes))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind((host.as_str(), port))
        .await
        .unwrap_or_else(|e| panic!("地址 {host}:{port} 绑定失败: {e}"));
    eprintln!(
        "[mineru-refine] HTTP transport 启动: http://{host}:{port}  (POST /refine, POST /refine/stream, GET /health; max_body={}MiB)",
        max_body_bytes / (1024 * 1024)
    );
    axum::serve(listener, app).await.expect("server 异常退出");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn max_body_bytes_parsing_and_clamping() {
        assert_eq!(parse_max_body_bytes(None), 64 * 1024 * 1024);
        assert_eq!(parse_max_body_bytes(Some("0")), 64 * 1024 * 1024);
        assert_eq!(parse_max_body_bytes(Some("bad")), 64 * 1024 * 1024);
        assert_eq!(parse_max_body_bytes(Some("128")), 128 * 1024 * 1024);
        assert_eq!(parse_max_body_bytes(Some("99999")), 1024 * 1024 * 1024);
    }

    #[tokio::test]
    async fn request_accepts_model_config_and_concurrency_and_enforces_image_root() {
        struct TempCleanup(PathBuf);
        impl Drop for TempCleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let unique = format!(
            "mineru_refine_srv_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let root = std::env::temp_dir().join(unique);
        let _cleanup = TempCleanup(root.clone());
        let allowed = root.join("allowed");
        let subdir = allowed.join("doc1");
        let outside = root.join("outside");
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let state = AppState {
            allowed_image_root: Some(allowed.clone()),
        };

        let ok_req: RefineRequest = serde_json::from_value(json!({
            "items": [],
            "concurrency": 4,
            "imageDir": subdir.to_str().unwrap(),
            "modelConfig": {
                "reasoning": { "provider": "deepseek", "model": "deepseek-chat" }
            }
        }))
        .unwrap();
        let (_, opts) = into_parts(ok_req, &state).await.unwrap();
        assert_eq!(opts.concurrency, Some(4));
        assert!(opts.model_config.is_some());
        assert_eq!(
            opts.image_dir,
            Some(std::fs::canonicalize(&subdir).unwrap())
        );

        // concurrency = 0 拒绝
        let zero_req: RefineRequest =
            serde_json::from_value(json!({ "items": [], "concurrency": 0 })).unwrap();
        assert!(into_parts(zero_req, &state).await.is_err());

        // allowed_image_root 之外的目录拒绝
        let outside_req: RefineRequest = serde_json::from_value(json!({
            "items": [],
            "imageDir": outside.to_str().unwrap()
        }))
        .unwrap();
        assert!(into_parts(outside_req, &state).await.is_err());

        // 通过 ../ 逃出允许根目录也拒绝
        let escape_str = format!("{}/../outside", subdir.display());
        let escape_req: RefineRequest = serde_json::from_value(json!({
            "items": [],
            "imageDir": escape_str
        }))
        .unwrap();
        assert!(into_parts(escape_req, &state).await.is_err());
    }

    #[tokio::test]
    async fn sse_stream_drop_aborts_background_task() {
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let (_tx, rx) = mpsc::unbounded::<Event>();
        let task = tokio::spawn(async move {
            let _guard = DropFlag(flag);
            std::future::pending::<()>().await;
        });

        let stream = CancelOnDropStream { rx, task };
        tokio::task::yield_now().await;
        assert!(!cancelled.load(Ordering::SeqCst));
        drop(stream);
        for _ in 0..20 {
            if cancelled.load(Ordering::SeqCst) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(cancelled.load(Ordering::SeqCst));
    }
}
