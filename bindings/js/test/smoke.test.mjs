// 绑定层冒烟（不打网络）：原生模块加载、detect/render 正确、refine 形状正确。
// 核心逻辑的全量测试在 Rust 侧（cargo test）。

import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  DEGRADE_VERSION,
  detectSuspects,
  renderMarkdown,
  REFINE_LOGIC_VERSION,
  refine,
} from "../index.js";

const items = [
  { type: "text", text: "第一章 总则", text_level: 1, page_idx: 0, bbox: [50, 40, 550, 60] },
  { type: "text", text: "- 3 -", page_idx: 1, bbox: [50, 780, 550, 800] },
];

test("常量与导出", () => {
  assert.match(REFINE_LOGIC_VERSION, /^\d+\.\d+\.\d+$/);
  assert.match(DEGRADE_VERSION, /^d\d+$/);
  assert.equal(typeof refine, "function");
});

test("detectSuspects：混入正文的页码被标记", () => {
  const sus = detectSuspects(items);
  assert.equal(sus.length, 1);
  assert.equal(sus[0].kind, "page_artifact");
  assert.equal(sus[0].itemId, "it_0002");
  assert.equal(sus[0].hasOp, true);
});

test("renderMarkdown：标题与段落", () => {
  assert.equal(renderMarkdown(items), "# 第一章 总则\n\n- 3 -\n");
});

test("refine：非法输入或非函数回调直接报错（不是静默吞）", async () => {
  await assert.rejects(() => refine({ not: "an array" }), /content_list/);
  assert.throws(() => refine(items, {}, {}), /function/i);
  assert.throws(() => refine(items, {}, undefined, {}), /function/i);
  assert.throws(() => refine(items, {}, undefined, undefined, {}), /function/i);
  assert.throws(() => refine(items, {}, undefined, undefined, undefined, {}), /function/i);
});

test("refine：自定义 chat 回调按 (messages, tools) 传参，兼容嵌套与扁平返回及 onProgress", async () => {
  const frames = [];
  let gotArgs = null;
  const nestedRes = await refine(
    items,
    {},
    (p) => frames.push(p),
    async (messages, tools) => {
      gotArgs = { msgIsArr: Array.isArray(messages), toolsIsArr: Array.isArray(tools) };
      return {
        message: {
          content: null,
          tool_calls: [
            {
              id: "c1",
              type: "function",
              function: {
                name: "drop",
                arguments: JSON.stringify({ id: "it_0002", reason: "页码" }),
              },
            },
          ],
        },
        finishReason: "tool_calls",
        usage: { promptTokens: 12, completionTokens: 4 },
      };
    },
  );
  assert.deepEqual(gotArgs, { msgIsArr: true, toolsIsArr: true });
  assert.equal(nestedRes.report.failOpen, false);
  assert.equal(nestedRes.items.length, 1);
  assert.equal(nestedRes.report.opCounts.drop, 1);
  assert.deepEqual(nestedRes.report.tokenUsage, { prompt: 12, completion: 4 });
  assert.ok(frames.length >= 2);
  assert.equal(frames[frames.length - 1].worklistRemaining, 0);

  // 扁平形态 + toolCalls 驼峰同样兼容
  const flatRes = await refine(items, {}, undefined, async () => ({
    content: null,
    toolCalls: [
      {
        id: "c2",
        type: "function",
        function: {
          name: "drop",
          arguments: JSON.stringify({ id: "it_0002", reason: "页码" }),
        },
      },
    ],
    usage: { prompt_tokens: 5, completion_tokens: 2 },
  }));
  assert.equal(flatRes.report.failOpen, false);
  assert.equal(flatRes.items.length, 1);

  // 顶层显式传 tool_calls: undefined + 诊断用 message.tool_calls：按扁平空响应处理，绝不执行嵌套调用
  const undefFlat = await refine(items, {}, undefined, async () => ({
    tool_calls: undefined,
    message: {
      tool_calls: [
        {
          id: "raw",
          type: "function",
          function: {
            name: "drop",
            arguments: JSON.stringify({ id: "it_0002", reason: "不应执行" }),
          },
        },
      ],
    },
  }));
  assert.equal(undefFlat.report.failOpen, false);
  assert.equal(undefFlat.items.length, 2);

  // 原型链继承的可枚举 toolCalls / usage 与自有 content 共存时不得被丢弃
  const inheritedFlat = await refine(items, {}, undefined, async () =>
    Object.assign(
      Object.create({
        toolCalls: [
          {
            id: "c_proto",
            type: "function",
            function: {
              name: "drop",
              arguments: JSON.stringify({ id: "it_0002", reason: "页码" }),
            },
          },
        ],
        usage: { prompt_tokens: 7, completion_tokens: 2 },
      }),
      { content: null },
    ),
  );
  assert.equal(inheritedFlat.report.failOpen, false);
  assert.equal(inheritedFlat.items.length, 1);
  assert.deepEqual(inheritedFlat.report.tokenUsage, { prompt: 7, completion: 2 });

  // class getter 暴露扁平 toolCalls=[] 时必须优先于诊断用 message.tool_calls
  class FilteredReply {
    message = {
      tool_calls: [
        {
          id: "diag",
          type: "function",
          function: {
            name: "drop",
            arguments: JSON.stringify({ id: "it_0002", reason: "诊断字段不应执行" }),
          },
        },
      ],
    };
    get toolCalls() {
      return [];
    }
  }
  const getterFlat = await refine(items, {}, undefined, async () => new FilteredReply());
  assert.equal(getterFlat.report.failOpen, false);
  assert.equal(getterFlat.items.length, 2);

  // 原型链上的非可枚举辅助方法（如 class 的 usage()）不得被误判为字段而触发 fail-open
  class ReplyWithHelperMethod {
    tool_calls = [
      {
        id: "c_method",
        type: "function",
        function: {
          name: "drop",
          arguments: JSON.stringify({ id: "it_0002", reason: "页码" }),
        },
      },
    ];
    usage() {
      return { prompt_tokens: 99 };
    }
  }
  const helperMethodRes = await refine(items, {}, undefined, async () => new ReplyWithHelperMethod());
  assert.equal(helperMethodRes.report.failOpen, false);
  assert.equal(helperMethodRes.items.length, 1);

  // 嵌套回复里合法规范 usage 与不可转 JSON 的 camelCase 别名 (NaN) 并存时，忽略非法别名、保留规范计数
  const nanAlias = await refine(items, {}, undefined, async () => ({
    message: {
      tool_calls: [
        {
          id: "c_nan",
          type: "function",
          function: {
            name: "drop",
            arguments: JSON.stringify({ id: "it_0002", reason: "页码" }),
          },
        },
      ],
    },
    usage: { prompt_tokens: 12, promptTokens: Number.NaN, completion_tokens: 3, completionTokens: Infinity },
  }));
  assert.equal(nanAlias.report.failOpen, false);
  assert.equal(nanAlias.items.length, 1);
  assert.deepEqual(nanAlias.report.tokenUsage, { prompt: 12, completion: 3 });

  // 嵌套 message 里位置数组形 tool_calls 必须被拒绝（fail-open），绝不执行
  const nestedArrTool = await refine(items, {}, undefined, async () => ({
    message: {
      tool_calls: [["c_arr", "function", ["drop", JSON.stringify({ id: "it_0002", reason: "数组不应执行" })]]],
    },
  }));
  assert.equal(nestedArrTool.report.failOpen, true);
  assert.equal(nestedArrTool.items.length, 2);

  // 无扁平字段时畸形 message（数组 / null / Buffer / Uint8Array）必须 fail-open，绝不静默当作空回复
  for (const badMsg of [[], null, "bad", Buffer.from("{}"), new Uint8Array([1, 2])]) {
    const malformed = await refine(items, {}, undefined, async () => ({ message: badMsg }));
    assert.equal(malformed.report.failOpen, true);
  }

  // >= 2^32 的 JS 安全整数与 u64 范围内的 BigInt token 计数均应无损保留
  const bigCount = 2 ** 32;
  const dismissCall = [{
    id: "c_usage",
    type: "function",
    function: { name: "dismiss", arguments: JSON.stringify({ id: "it_0002", reason: "测大整数 usage" }) },
  }];
  const bigUsage = await refine(items, {}, undefined, async () => ({
    content: null,
    tool_calls: dismissCall,
    usage: { promptTokens: bigCount, completion_tokens: bigCount + 7 },
  }));
  assert.equal(bigUsage.report.failOpen, false);
  assert.deepEqual(bigUsage.report.tokenUsage, { prompt: bigCount, completion: bigCount + 7 });

  const bigIntUsage = await refine(items, {}, undefined, async () => ({
    content: null,
    tool_calls: dismissCall,
    usage: { prompt_tokens: 12n, completionTokens: 34n },
  }));
  assert.equal(bigIntUsage.report.failOpen, false);
  assert.deepEqual(bigIntUsage.report.tokenUsage, { prompt: 12, completion: 34 });

  // 多次超大 BigInt 计数累加时饱和到 u64::MAX，不静默回绕为 0
  const twoSuspects = [
    ...items,
    { type: "text", text: "正文段落", page_idx: 2, bbox: [50, 40, 550, 60] },
    { type: "text", text: "- 4 -", page_idx: 2, bbox: [50, 780, 550, 800] },
  ];
  const satUsage = await refine(twoSuspects, {}, undefined, async () => ({
    content: null,
    tool_calls: [],
    usage: { promptTokens: 1n << 63n, completionTokens: 1n << 63n },
  }));
  assert.equal(satUsage.report.failOpen, false);
  const maxU64 = 2n ** 64n - 1n;
  assert.deepEqual(satUsage.report.tokenUsage, { prompt: maxU64, completion: maxU64 });

  // 数组上的 .map 被遮蔽时仍按索引正常拷贝（不调用用户数组的 .map 方法）
  const shadowedCalls = [
    {
      id: "c_shadow",
      type: "function",
      function: {
        name: "drop",
        arguments: JSON.stringify({ id: "it_0002", reason: "页码" }),
      },
    },
  ];
  shadowedCalls.map = undefined;
  const shadowRes = await refine(items, {}, undefined, async () => ({ tool_calls: shadowedCalls }));
  assert.equal(shadowRes.report.failOpen, false);
  assert.equal(shadowRes.items.length, 1);

  // 标量字段含循环引用对象时必须在进入 N-API 前拒绝并触发 fail-open（不崩溃进程）
  const circular = {};
  circular.self = circular;
  const circRes = await refine(items, {}, undefined, async () => ({ content: circular }));
  assert.equal(circRes.report.failOpen, true);
  assert.equal(circRes.items.length, 2);

  // 数组返回与 prompt_tokens: null 均应判非法并触发 fail-open（绝不把数组当成位置参数执行）
  const arrRet = await refine(items, {}, undefined, async () => [
    {
      tool_calls: [
        {
          id: "arr",
          type: "function",
          function: {
            name: "drop",
            arguments: JSON.stringify({ id: "it_0002", reason: "数组不应执行" }),
          },
        },
      ],
    },
  ]);
  assert.equal(arrRet.report.failOpen, true);
  assert.equal(arrRet.items.length, 2);

  const nullUsage = await refine(items, {}, undefined, async () => ({
    content: null,
    tool_calls: [],
    usage: { prompt_tokens: null, promptTokens: 5 },
  }));
  assert.equal(nullUsage.report.failOpen, true);
});

test("refine：自定义 visionJudge / visionTranscribe 按多参数 (Buffer, ...) 传参", async () => {
  const dir = mkdtempSync(join(tmpdir(), "mineru-refine-js-test-"));
  try {
    mkdirSync(join(dir, "images"));
    const pngStub = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
    writeFileSync(join(dir, "images/a.png"), pngStub);
    writeFileSync(join(dir, "images/b.png"), pngStub);

    const splitTables = [
      {
        type: "table",
        img_path: "images/a.png",
        table_body: "<table><tr><td>指标</td><td>数值</td></tr><tr><td>收入</td><td>100</td></tr></table>",
        table_caption: ["表1 财务"],
        page_idx: 0,
        bbox: [50, 100, 550, 700],
      },
      {
        type: "table",
        img_path: "images/b.png",
        table_body: "<table><tr><td>指标</td><td>数值</td></tr><tr><td>利润</td><td>20</td></tr></table>",
        table_caption: [],
        page_idx: 1,
        bbox: [50, 50, 550, 300],
      },
    ];

    let judgeArgs = null;
    const merged = await refine(
      splitTables,
      { imageDir: dir },
      undefined,
      async () => ({ message: { content: null, tool_calls: [] } }),
      async (imgA, imgB) => {
        judgeArgs = { aBuf: Buffer.isBuffer(imgA), bBuf: Buffer.isBuffer(imgB) };
        return { verdict: "merge", reason: "同一张跨页表", usage: { promptTokens: 30, completionTokens: 5 } };
      },
    );
    assert.deepEqual(judgeArgs, { aBuf: true, bBuf: true });
    assert.equal(merged.report.failOpen, false);
    assert.equal(merged.items.length, 1);
    assert.equal(merged.report.opCounts.mergeTable, 1);

    // 仅传 visionTranscribe（不传 visionJudge）也能跑乱码重转写
    const garbledTable = [
      {
        type: "table",
        img_path: "images/a.png",
        table_body:
          "<table><tr><td>代格</td><td>目择值</td><td>数据来酒</td></tr>" +
          "<tr><td>数更来潭</td><td>道术率系计</td><td>境开絕螺斯试</td></tr>" +
          "<tr><td>旻意项过充理</td><td>目择值格</td><td>数据来酒项</td></tr></table>",
        table_caption: ["表2"],
        page_idx: 0,
        bbox: [50, 100, 550, 500],
      },
    ];
    let transcribeArgs = null;
    const rewritten = await refine(
      garbledTable,
      { imageDir: dir, rewriteGarbledTables: true },
      undefined,
      async () => ({ message: { content: null, tool_calls: [] } }),
      undefined,
      async (img, cellsRender) => {
        transcribeArgs = { imgBuf: Buffer.isBuffer(img), hasRender: typeof cellsRender === "string" && cellsRender.includes("第0行") };
        return {
          cells: [
            { row: 0, col: 0, text: "代码" },
            { row: 0, col: 1, text: "目标值" },
            { row: 0, col: 2, text: "数据来源" },
            { row: 1, col: 0, text: "数据来源" },
            { row: 1, col: 1, text: "通过率统计" },
            { row: 1, col: 2, text: "综合性能测试" },
          ],
        };
      },
    );
    assert.deepEqual(transcribeArgs, { imgBuf: true, hasRender: true });
    assert.equal(rewritten.report.failOpen, false);
    assert.ok(rewritten.report.tableRewrites.length > 0);

    // 同步抛错（含非 Error 原始值字符串）的 visionTranscribe 不崩溃进程（遵循 fail-open / 搁置契约）
    for (const errVal of [new Error("sync boom"), "raw string boom"]) {
      const shelved = await refine(
        garbledTable,
        { imageDir: dir, rewriteGarbledTables: true },
        undefined,
        async () => ({ message: { content: null, tool_calls: [] } }),
        undefined,
        () => {
          throw errVal;
        },
      );
      assert.equal(shelved.report.failOpen, false);
      assert.equal(shelved.report.tableRewrites, undefined);
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
