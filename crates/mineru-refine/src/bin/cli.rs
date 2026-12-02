// CLI transport（备选，首选是 HTTP）：stdin 收 JSON、stdout 回 JSON，subprocess 调用。
// stdin 形如 { "items": [...], "sha256"?: "...", "maxIterations"?: n, "concurrency"?: n,
//              "imageDir"?: "/abs/path", "fixOcrConfusion"?: bool,
//              "extraConfusionPairs"?: ["0D", ...], "rewriteGarbledTables"?: bool,
//              "degradeGarbledTables"?: bool,
//              "modelConfig"?: { "reasoning"?: {...}, "vision"?: {...} } }
// 或直接是 items 数组。命令行参数支持 `--concurrency <N>`（覆盖 stdin 中的 concurrency）。
// imageDir 指向 MinerU 产物目录（含 images/），提供则启用视觉裁决。
// fixOcrConfusion 开启 OCR 字符混淆修正层；rewriteGarbledTables 开启重度乱码表的
// 视觉重转写层（需要 imageDir）；degradeGarbledTables 开启乱码表降级兜底
//（重转写救不回 → 整项降级为 image，纯机械）——均 opt-in，见 lib 文档。
// modelConfig 配置驱动换模型（genai 多厂商），见 docs/model-abstraction.md。
//
// 跑：  cat content_list.json | mineru-refine [--concurrency 8]

use mineru_refine::{MineruItem, Progress, RefineOptions, refine};
use serde_json::Value;
use std::io::Read;
use std::process::exit;
use std::sync::Arc;

#[derive(Default, Debug, PartialEq, Eq)]
struct CliArgs {
    concurrency: Option<usize>,
}

fn parse_positive_usize(raw: &str, flag: &str) -> Result<usize, String> {
    let n = raw
        .trim()
        .parse::<usize>()
        .map_err(|_| format!("{flag} 必须是正整数，收到 {raw:?}"))?;
    if n == 0 {
        return Err(format!("{flag} 必须是正整数，不能为 0"));
    }
    Ok(n)
}

fn parse_cli_args(args: impl IntoIterator<Item = String>) -> Result<CliArgs, String> {
    let mut out = CliArgs::default();
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        if arg == "--concurrency" {
            let val = iter
                .next()
                .ok_or_else(|| "--concurrency 缺少参数值".to_string())?;
            out.concurrency = Some(parse_positive_usize(&val, "--concurrency")?);
        } else if let Some(val) = arg.strip_prefix("--concurrency=") {
            out.concurrency = Some(parse_positive_usize(val, "--concurrency")?);
        } else {
            return Err(format!("未知命令行参数: {arg}（支持 --concurrency <N>）"));
        }
    }
    Ok(out)
}

fn parse_stdin_payload(
    raw: &str,
    cli: &CliArgs,
) -> Result<(Vec<MineruItem>, RefineOptions), String> {
    let parsed: Value =
        serde_json::from_str(raw).map_err(|e| format!("stdin 不是合法 JSON: {e}"))?;

    let (items_value, mut opts) = match parsed {
        Value::Array(_) => (parsed, RefineOptions::default()),
        Value::Object(ref obj) => {
            // 严格解析：含非字符串元素是配置错误，早抛不静默吞（与 HTTP server 的 serde 行为一致）
            let extra_confusion_pairs = match obj.get("extraConfusionPairs") {
                None => vec![],
                Some(v) => serde_json::from_value::<Vec<String>>(v.clone())
                    .map_err(|e| format!("extraConfusionPairs 必须是字符串数组: {e}"))?,
            };
            // T1 配置驱动换模型：{ reasoning?: {...}, vision?: {...} }（见 docs/model-abstraction.md）
            let model_config = match obj.get("modelConfig") {
                None => None,
                Some(v) => Some(
                    serde_json::from_value(v.clone())
                        .map_err(|e| format!("modelConfig 配置非法: {e}"))?,
                ),
            };
            let concurrency = match obj.get("concurrency") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    let n = serde_json::from_value::<usize>(v.clone())
                        .map_err(|e| format!("concurrency 必须是正整数: {e}"))?;
                    if n == 0 {
                        return Err("concurrency 必须是正整数，不能为 0".into());
                    }
                    Some(n)
                }
            };
            let opts = RefineOptions {
                sha256: obj
                    .get("sha256")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                max_iterations: obj.get("maxIterations").and_then(Value::as_u64),
                concurrency,
                image_dir: obj.get("imageDir").and_then(Value::as_str).map(Into::into),
                fix_ocr_confusion: obj
                    .get("fixOcrConfusion")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                extra_confusion_pairs,
                rewrite_garbled_tables: obj
                    .get("rewriteGarbledTables")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                degrade_garbled_tables: obj
                    .get("degradeGarbledTables")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                model_config,
                ..RefineOptions::default()
            };
            (obj.get("items").cloned().unwrap_or(Value::Null), opts)
        }
        _ => (Value::Null, RefineOptions::default()),
    };

    if let Some(c) = cli.concurrency {
        opts.concurrency = Some(c);
    }

    let items: Vec<MineruItem> = serde_json::from_value(items_value)
        .map_err(|e| format!("items 必须是数组（content_list）: {e}"))?;
    Ok((items, opts))
}

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();

    let cli = match parse_cli_args(std::env::args().skip(1)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[mineru-refine] {e}");
            exit(2);
        }
    };

    let mut raw = String::new();
    if std::io::stdin().read_to_string(&mut raw).is_err() || raw.trim().is_empty() {
        eprintln!("[mineru-refine] stdin 为空 — 需要 content_list JSON");
        exit(2);
    }

    let (items, mut opts) = match parse_stdin_payload(&raw, &cli) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[mineru-refine] {e}");
            exit(2);
        }
    };

    // 进度走 stderr 的 NDJSON（stdout 仍是纯结果 JSON）：每行 `[mineru-refine:progress] {…}`，
    // subprocess 调用方按前缀过滤即可拿到清洗阶段实时进度。
    opts.progress = Some(Arc::new(|p: Progress| {
        eprintln!(
            "[mineru-refine:progress] {}",
            serde_json::to_string(&p).expect("Progress 序列化不可能失败")
        );
    }));

    let result = refine(items, opts).await;
    println!(
        "{}",
        serde_json::to_string(&result).expect("RefineResult 序列化不可能失败")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_concurrency_parsing_and_stdin_override() {
        assert_eq!(
            parse_cli_args(Vec::<String>::new()).unwrap().concurrency,
            None
        );
        assert_eq!(
            parse_cli_args(["--concurrency".into(), "4".into()])
                .unwrap()
                .concurrency,
            Some(4)
        );
        assert_eq!(
            parse_cli_args(["--concurrency=2".into()])
                .unwrap()
                .concurrency,
            Some(2)
        );
        assert!(parse_cli_args(["--concurrency".into(), "0".into()]).is_err());
        assert!(parse_cli_args(["--concurrency".into()]).is_err());
        assert!(parse_cli_args(["--unknown".into()]).is_err());

        // stdin concurrency 与 --concurrency 覆盖
        let (_, opts1) =
            parse_stdin_payload(r#"{"items":[],"concurrency":3}"#, &CliArgs::default()).unwrap();
        assert_eq!(opts1.concurrency, Some(3));

        let (_, opts2) = parse_stdin_payload(
            r#"{"items":[],"concurrency":3}"#,
            &CliArgs {
                concurrency: Some(6),
            },
        )
        .unwrap();
        assert_eq!(opts2.concurrency, Some(6));

        let (_, opts3) = parse_stdin_payload(
            r#"[]"#,
            &CliArgs {
                concurrency: Some(2),
            },
        )
        .unwrap();
        assert_eq!(opts3.concurrency, Some(2));

        assert!(
            parse_stdin_payload(r#"{"items":[],"concurrency":0}"#, &CliArgs::default()).is_err()
        );
    }
}
