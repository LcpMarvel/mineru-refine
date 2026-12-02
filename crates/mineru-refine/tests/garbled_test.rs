// 乱码表视觉重转写层（rewrite_garbled_tables）：金样本、闸门防御、整表回退、
// 层级搁置、配置早抛、缓存隔离。全程 mock 视觉客户端，不打网络。

mod common;

use common::{ExplodingChat, FnLoader, FnTableVision, items_of};
use mineru_refine::llm::{LlmError, TableTranscription, TranscribedCell, Usage, VisionClient};
use mineru_refine::{RefineOptions, cache_key_for_opts, refine};
use serde_json::json;
use std::sync::Arc;

fn cell(row: usize, col: usize, text: &str) -> TranscribedCell {
    TranscribedCell {
        row,
        col,
        text: text.to_string(),
    }
}

fn transcription(cells: Vec<TranscribedCell>) -> TableTranscription {
    TableTranscription {
        cells,
        invalid: 0,
        usage: Usage {
            prompt_tokens: 500,
            completion_tokens: 80,
        },
    }
}

/// 一张重度乱码表（覆盖率实测 ≈0.47 < 0.55）+ 一张干净表（不该被送审）。
/// 零文本疑点：核心 loop 一次 LLM 都不该打（chat 用 ExplodingChat 断言）。
fn doc_with_garbled_table() -> Vec<mineru_refine::MineruItem> {
    items_of(json!([
        {
            "type": "table",
            "table_body": "<table><tr><td>代格</td><td>目择值</td><td>比校方式</td><td>数据来酒</td></tr><tr><td>数更来潭</td><td>楼心</td><td>道术率</td><td>系计数据</td></tr><tr><td>合格军</td><td>提交方式</td><td>测试合格率</td><td>81.36%</td><td></td></tr></table>",
            "table_caption": ["表1 绩效指标定义"],
            "img_path": "images/garbled.jpg",
            "page_idx": 0,
            "bbox": [50, 40, 550, 200],
        },
        {
            "type": "table",
            "table_body": "<table><tr><td>指标名称</td><td>数据来源</td><td>比较方式</td></tr><tr><td>测试合格率</td><td>累计数据</td><td>提交方式</td></tr></table>",
            "table_caption": ["表2 干净表"],
            "img_path": "images/clean.jpg",
            "page_idx": 0,
            "bbox": [50, 240, 550, 400],
        },
    ]))
}

/// 金样本修正：把 ZBZ-047 实测病例改回正写（覆盖率 0.47 → 0.89）。
fn golden_cells() -> Vec<TranscribedCell> {
    vec![
        cell(0, 0, "代码"),
        cell(0, 1, "目标值"),
        cell(0, 2, "比较方式"),
        cell(0, 3, "数据来源"),
        cell(1, 0, "数据来源"),
        cell(1, 1, "核心"),
        cell(1, 2, "直通率"),
        cell(1, 3, "累计数据"),
        cell(2, 0, "合格率"),
    ]
}

fn loader_with_images() -> Arc<dyn mineru_refine::LoadImage> {
    Arc::new(FnLoader(|path: &str| {
        path.starts_with("images/").then(|| vec![0xFF, 0xD8, 0xFF])
    }))
}

fn run<V: VisionClient + 'static>(
    items: Vec<mineru_refine::MineruItem>,
    vision: Arc<V>,
    opts: RefineOptions,
) -> mineru_refine::RefineResult {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(refine(
        items,
        RefineOptions {
            chat: Some(Arc::new(ExplodingChat::new())),
            vision: Some(vision),
            log: Some(Arc::new(|_| {})),
            ..opts
        },
    ))
}

fn on() -> RefineOptions {
    RefineOptions {
        rewrite_garbled_tables: true,
        load_image: Some(loader_with_images()),
        ..RefineOptions::default()
    }
}

// ── 金样本 ──

#[test]
fn golden_garbled_table_rewritten_end_to_end() {
    let vision = Arc::new(FnTableVision::new(|_: &[u8], render: &str| {
        // 送审渲染必须带行列坐标系与当前乱码内容
        assert!(render.contains("第0行："));
        assert!(render.contains("「数据来酒」"));
        Ok(transcription(golden_cells()))
    }));
    let result = run(doc_with_garbled_table(), vision.clone(), on());

    assert!(!result.report.fail_open);
    assert_eq!(vision.call_count(), 1, "只有乱码表送审，干净表不送");

    let body = result.items[0].table_body().unwrap();
    for fixed in [
        "代码",
        "目标值",
        "比较方式",
        "数据来源",
        "核心",
        "直通率",
        "累计数据",
        "合格率",
    ] {
        assert!(body.contains(fixed), "重转写结果应含「{fixed}」: {body}");
    }
    for wrong in ["代格", "目择值", "来酒", "楼心", "合格军"] {
        assert!(!body.contains(wrong), "乱码「{wrong}」应已被替换: {body}");
    }
    // 标签骨架原样，未提案的格不动
    assert!(body.contains("<table><tr><td>"));
    assert!(body.contains("提交方式") && body.contains("81.36%"));
    // 干净表逐字节不动
    assert_eq!(
        result.items[1].table_body().unwrap(),
        doc_with_garbled_table()[1].table_body().unwrap()
    );

    // report：9 条整格替换，含撤销凭据
    assert_eq!(result.report.table_rewrites.len(), 9);
    assert_eq!(result.report.table_rewrite_rejected, 0);
    let first = &result.report.table_rewrites[0];
    assert_eq!((first.row, first.col), (0, 0));
    assert_eq!(
        (first.before.as_str(), first.after.as_str()),
        ("代格", "代码")
    );
    // token 计入总账
    assert_eq!(result.report.token_usage.prompt, 500);
    assert_eq!(result.report.token_usage.completion, 80);

    // provenance：每条 rewriteCell 的字符区间在新 table_body 中精确指向 after
    assert_eq!(result.provenance.len(), 9);
    let body_chars: Vec<char> = body.chars().collect();
    for (p, fix) in result.provenance.iter().zip(&result.report.table_rewrites) {
        assert_eq!(p.origin, "garbled_table");
        assert_eq!(p.op, "rewriteCell");
        assert_eq!(p.field, "table_body");
        let span: String = body_chars[p.char_start..p.char_end].iter().collect();
        assert_eq!(span, fix.after);
    }
}

// ── 闸门防御 ──

#[test]
fn structural_gates_reject_bad_proposals() {
    let vision = Arc::new(FnTableVision::new(|_: &[u8], _: &str| {
        let mut cells = golden_cells();
        cells.push(cell(9, 9, "不存在的格")); // 行列越界
        cells.push(cell(2, 1, "<b>提交方式</b>")); // 标签注入
        cells.push(cell(0, 0, "代号")); // 同格重复提案（只认第一条）
        Ok(transcription(cells))
    }));
    let result = run(doc_with_garbled_table(), vision, on());

    assert!(!result.report.fail_open);
    assert_eq!(result.report.table_rewrites.len(), 9, "合法提案照常落地");
    assert_eq!(result.report.table_rewrite_rejected, 3);
    let body = result.items[0].table_body().unwrap();
    assert!(body.contains("代码") && !body.contains("<b>"));
}

#[test]
fn misalignment_gates_reject_cell_shuffling() {
    // 实测病例：视觉模型在宽乱码表上行列错位，把别格内容张冠李戴过来
    let vision = Arc::new(FnTableVision::new(|_: &[u8], _: &str| {
        Ok(transcription(vec![
            cell(1, 1, "73.21%"),                         // 文字格被改成纯数值
            cell(0, 1, "目标值的的确确超长十四个字符啦"), // 长度量级不可比（3 字 → 14 字）
            cell(2, 1, "提交方法"),                       // 原格是正常内容，无资格
            cell(2, 3, "OK"),                             // 原格是纯数值，无资格
            cell(2, 4, "凭空填上内容"),                   // 原格是空格，无资格
        ]))
    }));
    let input = doc_with_garbled_table();
    let result = run(input.clone(), vision, on());

    assert!(!result.report.fail_open);
    assert!(result.report.table_rewrites.is_empty());
    assert_eq!(result.report.table_rewrite_rejected, 5);
    assert_eq!(
        result.items[0].table_body().unwrap(),
        input[0].table_body().unwrap(),
        "全部错位提案被拒：table_body 逐字节不动"
    );
}

#[test]
fn coverage_regression_reverts_whole_table() {
    // 把可重转写的乱码格"修复"成更不成词的鬼画符 → 覆盖率不升反降，整表回退
    let vision = Arc::new(FnTableVision::new(|_: &[u8], _: &str| {
        Ok(transcription(vec![
            cell(2, 0, "鬲圭彐殳"),
            cell(1, 1, "亍弋"),
        ]))
    }));
    let input = doc_with_garbled_table();
    let result = run(input.clone(), vision, on());

    assert!(!result.report.fail_open);
    assert!(result.report.table_rewrites.is_empty());
    assert_eq!(result.report.table_rewrite_rejected, 2);
    assert_eq!(
        result.items[0].table_body().unwrap(),
        input[0].table_body().unwrap(),
        "整表回退：table_body 逐字节不动"
    );
    assert!(result.provenance.is_empty());
}

// ── 层级搁置与配置 ──

#[test]
fn flag_off_never_calls_vision() {
    let vision = Arc::new(FnTableVision::new(|_: &[u8], _: &str| {
        Ok(transcription(golden_cells()))
    }));
    let input = doc_with_garbled_table();
    let result = run(
        input.clone(),
        vision.clone(),
        RefineOptions {
            load_image: Some(loader_with_images()),
            ..RefineOptions::default()
        },
    );

    assert!(!result.report.fail_open);
    assert_eq!(vision.call_count(), 0);
    assert!(result.report.table_rewrites.is_empty());
    assert_eq!(result.items[0].table_body(), input[0].table_body());
}

#[test]
fn flag_without_image_source_fails_open() {
    let vision = Arc::new(FnTableVision::new(|_: &[u8], _: &str| {
        Ok(transcription(golden_cells()))
    }));
    let input = doc_with_garbled_table();
    let result = run(
        input.clone(),
        vision,
        RefineOptions {
            rewrite_garbled_tables: true, // 但没给 image_dir / load_image
            ..RefineOptions::default()
        },
    );

    assert!(result.report.fail_open, "配置错误必须大声失败，不静默跳过");
    assert_eq!(result.items, input);
}

#[test]
fn vision_failure_shelves_table() {
    let vision = Arc::new(FnTableVision::new(|_: &[u8], _: &str| {
        Err(LlmError("视觉服务不可用（测试注入）".into()))
    }));
    let input = doc_with_garbled_table();
    let result = run(input.clone(), vision, on());

    assert!(!result.report.fail_open, "单表搁置不毁全局");
    assert!(result.report.table_rewrites.is_empty());
    assert_eq!(result.items[0].table_body(), input[0].table_body());
}

#[test]
fn missing_image_shelves_table() {
    let vision = Arc::new(FnTableVision::new(|_: &[u8], _: &str| {
        Ok(transcription(golden_cells()))
    }));
    let input = doc_with_garbled_table();
    let result = run(
        input.clone(),
        vision.clone(),
        RefineOptions {
            rewrite_garbled_tables: true,
            load_image: Some(Arc::new(FnLoader(|_: &str| None))),
            ..RefineOptions::default()
        },
    );

    assert!(!result.report.fail_open);
    assert_eq!(vision.call_count(), 0, "取不到图就不送审");
    assert_eq!(result.items[0].table_body(), input[0].table_body());
}

// ── 缓存隔离 ──

#[test]
fn cache_key_isolates_garbled_flag() {
    let off = RefineOptions::default();
    let on = RefineOptions {
        rewrite_garbled_tables: true,
        ..RefineOptions::default()
    };
    let both = RefineOptions {
        rewrite_garbled_tables: true,
        fix_ocr_confusion: true,
        ..RefineOptions::default()
    };
    let k_off = cache_key_for_opts("abc", &off);
    let k_on = cache_key_for_opts("abc", &on);
    let k_both = cache_key_for_opts("abc", &both);
    assert_ne!(k_off, k_on);
    assert_ne!(k_on, k_both);
    assert!(k_on.contains("garbled-"));
}

// ── 真实数据标定（test_data 不进 git，本地手动跑：cargo test -- --ignored garbled）──

#[test]
#[ignore = "需要本地 test_data/（gitignored）"]
fn calibration_on_real_documents() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test_data/mineru");
    let mut garbled_found = 0;
    for doc in std::fs::read_dir(&root).expect("test_data/mineru 不存在") {
        let path = doc.unwrap().path().join("content_list.json");
        let items: Vec<mineru_refine::MineruItem> =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for it in &items {
            let Some(tb) = it.table_body() else { continue };
            let detected = mineru_refine::garbled::detect_garbled_table(tb);
            let is_known_garbled = tb.contains("数据来酒");
            if is_known_garbled {
                garbled_found += 1;
                assert!(detected.is_some(), "已知乱码表必须被检出");
            } else {
                assert!(detected.is_none(), "正常表误报（{path:?}）：{:?}", detected);
            }
        }
    }
    assert_eq!(garbled_found, 1, "标定语料里应恰有一张已知乱码表");
}

// ── 乱码表降级兜底（degrade_garbled_tables）──

mod degrade {
    use super::*;
    use mineru_refine::agent_loop::Logger;
    use mineru_refine::garbled::degrade_garbled_tables;
    use mineru_refine::id::assign_ids;

    fn run(
        items: Vec<mineru_refine::MineruItem>,
    ) -> (
        Vec<mineru_refine::types::RefItem>,
        mineru_refine::garbled::DegradeOutcome,
    ) {
        let (mut ref_items, _) = assign_ids(&items);
        let log: Logger = Arc::new(|_| {});
        let out = degrade_garbled_tables(&mut ref_items, &log);
        (ref_items, out)
    }

    #[test]
    fn garbled_table_with_image_degrades_to_image_clean_table_untouched() {
        let (items, o) = run(doc_with_garbled_table());
        assert_eq!(o.degraded, 1);
        // 乱码表 → image：body 删除、caption 改挂 image_caption、img_path 保留
        let it = &items[0].item;
        assert_eq!(it.item_type(), "image");
        assert!(it.table_body().is_none());
        assert!(it.0.get("table_caption").is_none());
        assert_eq!(
            it.str_array("image_caption").unwrap(),
            vec!["表1 绩效指标定义"]
        );
        assert_eq!(it.img_path().unwrap(), "images/garbled.jpg");
        // removedSpans 留痕：含覆盖率
        assert_eq!(o.removed_spans.len(), 1);
        assert_eq!(o.removed_spans[0].text, "[table]");
        assert!(
            o.removed_spans[0]
                .reason
                .starts_with("garbled:degrade_to_image(coverage=0.")
        );
        // 干净表原样
        assert_eq!(items[1].item.item_type(), "table");
        assert!(items[1].item.table_body().is_some());
    }

    #[test]
    fn garbled_table_without_img_path_is_kept() {
        let mut docs = doc_with_garbled_table();
        docs[0].remove("img_path");
        let (items, o) = run(docs);
        assert_eq!(o.degraded, 0);
        assert_eq!(items[0].item.item_type(), "table");
        assert!(items[0].item.table_body().is_some());
    }

    #[tokio::test]
    async fn rescued_table_is_not_degraded_when_both_layers_on() {
        // 重转写层先救（金样本，覆盖率过阈值）→ 降级层自然跳过
        let vision = Arc::new(FnTableVision::new(|_: &[u8], _: &str| {
            Ok(transcription(golden_cells()))
        }));
        let r = refine(
            doc_with_garbled_table(),
            RefineOptions {
                chat: Some(Arc::new(ExplodingChat::new())),
                vision: Some(vision),
                load_image: Some(loader_with_images()),
                rewrite_garbled_tables: true,
                degrade_garbled_tables: true,
                ..RefineOptions::default()
            },
        )
        .await;
        assert!(!r.report.fail_open);
        assert!(!r.report.table_rewrites.is_empty());
        assert_eq!(r.report.table_degraded, 0);
        assert_eq!(r.items[0].item_type(), "table");
    }

    #[tokio::test]
    async fn unrescued_table_degrades_when_rewrite_layer_off() {
        // 只开降级层：不需要视觉客户端，纯机械
        let r = refine(
            doc_with_garbled_table(),
            RefineOptions {
                chat: Some(Arc::new(ExplodingChat::new())),
                degrade_garbled_tables: true,
                ..RefineOptions::default()
            },
        )
        .await;
        assert!(!r.report.fail_open);
        assert_eq!(r.report.table_degraded, 1);
        assert_eq!(r.items[0].item_type(), "image");
        assert!(
            r.report
                .removed_spans
                .iter()
                .any(|s| s.reason.starts_with("garbled:degrade_to_image"))
        );
    }

    #[test]
    fn degrade_flag_enters_cache_key() {
        let base = RefineOptions::default();
        let on = RefineOptions {
            degrade_garbled_tables: true,
            ..RefineOptions::default()
        };
        assert_ne!(
            cache_key_for_opts("abc", &base),
            cache_key_for_opts("abc", &on)
        );
        assert!(cache_key_for_opts("abc", &on).contains(":degrade-d1"));
    }

    #[tokio::test]
    async fn merged_garbled_table_expands_all_pages_on_degrade_and_skips_rewrite() {
        use mineru_refine::garbled::rewrite_garbled_tables;
        use mineru_refine::ops::{ApplyContext, ApplyResult, apply_op_checked};
        use mineru_refine::types::OpCall;
        use std::collections::HashSet;

        let docs = items_of(json!([
            {
                "type": "table",
                "table_body": "<table><tr><td>代格</td><td>目择值</td><td>比校方式</td><td>数据来酒</td></tr><tr><td>数更来潭</td><td>楼心</td><td>道术率</td><td>系计数据</td></tr></table>",
                "table_caption": ["表2 跨页乱码表"],
                "img_path": "images/page1_tbl.jpg",
                "page_idx": 0,
                "bbox": [10, 500, 900, 950],
            },
            {
                "type": "table",
                "table_body": "<table><tr><td>合格军</td><td>数更来潭</td><td>楼心</td><td>目择值</td></tr><tr><td>比校方式</td><td>数据来酒</td><td>道术率</td><td>代格</td></tr></table>",
                "table_footnote": ["注：来自内部统计"],
                "img_path": "images/page2_tbl.jpg",
                "page_idx": 1,
                "bbox": [10, 50, 900, 420],
            },
            {
                "type": "table",
                "table_body": "<table><tr><td>代格</td><td>目择值</td><td>道术率</td><td>合格军</td></tr></table>",
                "img_path": "images/page3_tbl.jpg",
                "page_idx": 2,
                "bbox": [10, 60, 900, 260],
            },
        ]));

        let (ref_items, next_id) = assign_ids(&docs);
        let valid_pages: HashSet<i64> = [0, 1, 2].into_iter().collect();
        let ctx = ApplyContext {
            next_id: &next_id,
            droppable_ids: None,
            droppable_caption_ids: None,
            valid_pages: &valid_pages,
        };

        // 连续两次 mergeTable 合成 3 页跨页表
        let ApplyResult::Ok {
            items: merged_12, ..
        } = apply_op_checked(
            &ref_items,
            &OpCall::MergeTable {
                id_a: ref_items[0].id.clone(),
                id_b: ref_items[1].id.clone(),
            },
            &ctx,
        )
        else {
            panic!("首次 mergeTable 应成功");
        };
        let ApplyResult::Ok {
            items: merged_123, ..
        } = apply_op_checked(
            &merged_12,
            &OpCall::MergeTable {
                id_a: merged_12[0].id.clone(),
                id_b: merged_12[1].id.clone(),
            },
            &ctx,
        )
        else {
            panic!("二次 mergeTable 应成功");
        };
        assert_eq!(merged_123.len(), 1);
        assert_eq!(merged_123[0].merged_sources.len(), 3);

        // 重转写层跳过多页合并表（绝不调用视觉模型）
        let vision = Arc::new(FnTableVision::new(|_: &[u8], _: &str| {
            panic!("多页合并表不应送单图视觉重转写")
        }));
        let log: Logger = Arc::new(|_| {});
        let (mut after_rw, rw_out) =
            rewrite_garbled_tables(merged_123.clone(), vision, loader_with_images(), 2, &log).await;
        assert!(rw_out.fixes.is_empty());

        // 降级层：所有来源页均有图 → 展开为 3 张独立 image，首图带 caption、尾图带 footnote
        let deg = degrade_garbled_tables(&mut after_rw, &log);
        assert_eq!(deg.degraded, 1);
        assert_eq!(after_rw.len(), 3);
        assert_eq!(after_rw[0].item.item_type(), "image");
        assert_eq!(after_rw[0].item.img_path(), Some("images/page1_tbl.jpg"));
        assert_eq!(after_rw[0].item.page_idx(), Some(0));
        assert_eq!(
            after_rw[0].item.str_array("image_caption").unwrap(),
            vec!["表2 跨页乱码表"]
        );
        assert!(after_rw[0].item.0.get("image_footnote").is_none());

        assert_eq!(after_rw[1].item.item_type(), "image");
        assert_eq!(after_rw[1].item.img_path(), Some("images/page2_tbl.jpg"));
        assert_eq!(after_rw[1].item.page_idx(), Some(1));
        assert!(after_rw[1].item.0.get("image_caption").is_none());
        assert!(after_rw[1].item.0.get("image_footnote").is_none());

        assert_eq!(after_rw[2].item.item_type(), "image");
        assert_eq!(after_rw[2].item.img_path(), Some("images/page3_tbl.jpg"));
        assert_eq!(after_rw[2].item.page_idx(), Some(2));
        assert!(after_rw[2].item.0.get("image_caption").is_none());
        assert_eq!(
            after_rw[2].item.str_array("image_footnote").unwrap(),
            vec!["注：来自内部统计"]
        );

        // 若任一来源页缺 img_path → 拒绝降级以防静默丢页
        let mut missing_page = merged_123;
        missing_page[0].merged_sources[1].img_path.clear();
        let deg_skip = degrade_garbled_tables(&mut missing_page, &log);
        assert_eq!(deg_skip.degraded, 0);
        assert_eq!(missing_page.len(), 1);
        assert_eq!(missing_page[0].item.item_type(), "table");
    }

    #[test]
    fn merged_garbled_table_degrade_restores_intervening_page_furniture_order() {
        use mineru_refine::ops::{ApplyContext, ApplyResult, apply_op_checked};
        use mineru_refine::types::OpCall;
        use std::collections::HashSet;

        // 真实跨页序列：p0 表 → p0 页脚 → p1 页眉 → p1 表 → p1 页脚 → p2 页眉 → p2 表 → p2 尾页脚
        let docs = items_of(json!([
            {
                "type": "table",
                "table_body": "<table><tr><td>代格</td><td>目择值</td><td>比校方式</td><td>数据来酒</td></tr><tr><td>数更来潭</td><td>楼心</td><td>道术率</td><td>系计数据</td></tr></table>",
                "table_caption": ["表3 跨页含家具乱码表"],
                "img_path": "images/p0.jpg",
                "page_idx": 0,
                "bbox": [10, 500, 900, 900],
            },
            { "type": "footer", "text": "第1页页脚", "page_idx": 0, "bbox": [10, 950, 900, 980] },
            { "type": "header", "text": "第2页页眉", "page_idx": 1, "bbox": [10, 10, 900, 40] },
            {
                "type": "table",
                "table_body": "<table><tr><td>合格军</td><td>数更来潭</td><td>楼心</td><td>目择值</td></tr><tr><td>比校方式</td><td>数据来酒</td><td>道术率</td><td>代格</td></tr></table>",
                "img_path": "images/p1.jpg",
                "page_idx": 1,
                "bbox": [10, 50, 900, 880],
            },
            { "type": "footer", "text": "第2页页脚", "page_idx": 1, "bbox": [10, 950, 900, 980] },
            { "type": "header", "text": "第3页页眉", "page_idx": 2, "bbox": [10, 10, 900, 40] },
            {
                "type": "table",
                "table_body": "<table><tr><td>代格</td><td>目择值</td><td>道术率</td><td>合格军</td></tr></table>",
                "table_footnote": ["注：完"],
                "img_path": "images/p2.jpg",
                "page_idx": 2,
                "bbox": [10, 50, 900, 300],
            },
            { "type": "footer", "text": "第3页尾页脚", "page_idx": 2, "bbox": [10, 950, 900, 980] },
        ]));
        let (ref_items, next_id) = assign_ids(&docs);
        let valid_pages: HashSet<i64> = [0, 1, 2].into_iter().collect();
        let ctx = ApplyContext {
            next_id: &next_id,
            droppable_ids: None,
            droppable_caption_ids: None,
            valid_pages: &valid_pages,
        };

        // 连续合并三页表：mergeTable 把页间家具挪到合并表之后
        let ApplyResult::Ok {
            items: merged_12, ..
        } = apply_op_checked(
            &ref_items,
            &OpCall::MergeTable {
                id_a: ref_items[0].id.clone(),
                id_b: ref_items[3].id.clone(),
            },
            &ctx,
        )
        else {
            panic!("首次 mergeTable 应成功");
        };
        let t3_id = merged_12
            .iter()
            .find(|r| r.item.img_path() == Some("images/p2.jpg"))
            .unwrap()
            .id
            .clone();
        let ApplyResult::Ok {
            items: mut merged_123,
            ..
        } = apply_op_checked(
            &merged_12,
            &OpCall::MergeTable {
                id_a: merged_12[0].id.clone(),
                id_b: t3_id,
            },
            &ctx,
        )
        else {
            panic!("二次 mergeTable 应成功");
        };

        let log: Logger = Arc::new(|_| {});
        let deg = degrade_garbled_tables(&mut merged_123, &log);
        assert_eq!(deg.degraded, 1);

        // 降级后必须恢复原始页序：img p0 → footer p0 → header p1 → img p1 → footer p1 → header p2 → img p2 → footer p2
        let summary: Vec<(&str, Option<i64>, &str)> = merged_123
            .iter()
            .map(|r| {
                (
                    r.item.item_type(),
                    r.item.page_idx(),
                    r.item.img_path().or_else(|| r.item.text()).unwrap_or(""),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("image", Some(0), "images/p0.jpg"),
                ("footer", Some(0), "第1页页脚"),
                ("header", Some(1), "第2页页眉"),
                ("image", Some(1), "images/p1.jpg"),
                ("footer", Some(1), "第2页页脚"),
                ("header", Some(2), "第3页页眉"),
                ("image", Some(2), "images/p2.jpg"),
                ("footer", Some(2), "第3页尾页脚"),
            ]
        );
    }

    #[test]
    fn merged_garbled_table_restores_furniture_even_after_extract_caption_after() {
        use mineru_refine::ops::{ApplyContext, ApplyResult, apply_op_checked};
        use mineru_refine::types::{ExtractPosition, OpCall};
        use std::collections::HashSet;

        let docs = items_of(json!([
            {
                "type": "table",
                "table_body": "<table><tr><td>代格</td><td>目择值</td><td>比校方式</td><td>数据来酒</td></tr><tr><td>数更来潭</td><td>楼心</td><td>道术率</td><td>系计数据</td></tr></table>",
                "table_caption": ["表4 跨页表", "4.6 后续小节标题"],
                "img_path": "images/p0.jpg",
                "page_idx": 0,
                "bbox": [10, 500, 900, 900],
            },
            { "type": "footer", "text": "第1页页脚", "page_idx": 0, "bbox": [10, 950, 900, 980] },
            { "type": "header", "text": "第2页页眉", "page_idx": 1, "bbox": [10, 10, 900, 40] },
            {
                "type": "table",
                "table_body": "<table><tr><td>合格军</td><td>数更来潭</td><td>楼心</td><td>目择值</td></tr><tr><td>比校方式</td><td>数据来酒</td><td>道术率</td><td>代格</td></tr></table>",
                "img_path": "images/p1.jpg",
                "page_idx": 1,
                "bbox": [10, 50, 900, 500],
            },
        ]));
        let (ref_items, next_id) = assign_ids(&docs);
        let valid_pages: HashSet<i64> = [0, 1].into_iter().collect();
        let ctx = ApplyContext {
            next_id: &next_id,
            droppable_ids: None,
            droppable_caption_ids: None,
            valid_pages: &valid_pages,
        };

        let ApplyResult::Ok { items: merged, .. } = apply_op_checked(
            &ref_items,
            &OpCall::MergeTable {
                id_a: ref_items[0].id.clone(),
                id_b: ref_items[3].id.clone(),
            },
            &ctx,
        ) else {
            panic!("mergeTable 应成功");
        };
        // extractCaption(After) 在合并表与被挪走的页间家具之间插入一个标题块
        let ApplyResult::Ok {
            items: mut extracted,
            ..
        } = apply_op_checked(
            &merged,
            &OpCall::ExtractCaption {
                id: merged[0].id.clone(),
                caption_index: 1,
                position: ExtractPosition::After,
                level: Some(2),
            },
            &ctx,
        )
        else {
            panic!("extractCaption 应成功");
        };
        assert_eq!(extracted[1].item.text(), Some("4.6 后续小节标题"));

        let log: Logger = Arc::new(|_| {});
        let deg = degrade_garbled_tables(&mut extracted, &log);
        assert_eq!(deg.degraded, 1);

        let summary: Vec<(&str, &str)> = extracted
            .iter()
            .map(|r| {
                (
                    r.item.item_type(),
                    r.item.img_path().or_else(|| r.item.text()).unwrap_or(""),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("image", "images/p0.jpg"),
                ("footer", "第1页页脚"),
                ("header", "第2页页眉"),
                ("image", "images/p1.jpg"),
                ("text", "4.6 后续小节标题"),
            ]
        );
    }
}
