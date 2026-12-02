import json
import re
import tempfile
import unittest
from dataclasses import dataclass
from pathlib import Path

import mineru_refine


@dataclass
class _MockChatReply:
    tool_calls: list
    finish_reason: str = "tool_calls"
    usage: dict = None


class PythonBindingTests(unittest.TestCase):
    def test_exports_and_pep561_typing_files(self):
        self.assertRegex(mineru_refine.REFINE_LOGIC_VERSION, r"^\d+\.\d+\.\d+$")
        self.assertRegex(mineru_refine.PROMPT_VERSION, r"^p\d+$")
        self.assertRegex(mineru_refine.CONFUSION_PROMPT_VERSION, r"^c\d+$")
        self.assertRegex(mineru_refine.GARBLED_PROMPT_VERSION, r"^g\d+$")
        self.assertRegex(mineru_refine.DEGRADE_VERSION, r"^d\d+$")
        self.assertTrue(bool(mineru_refine.MODEL_ID))
        for name in (
            "refine",
            "render_markdown",
            "detect_suspects",
            "clear_refine_cache",
            "RefineResult",
            "RefineReport",
            "WorkItem",
            "ModelConfig",
            "ProviderConfig",
            "Progress",
            "VisionProtocol",
        ):
            self.assertIn(name, mineru_refine.__all__)
            self.assertTrue(hasattr(mineru_refine, name), f"运行时缺少导出符号 {name}")

        pkg_dir = Path(mineru_refine.__file__).resolve().parent
        self.assertTrue((pkg_dir / "__init__.pyi").is_file(), "缺少 PEP 561 .pyi 类型存根")
        self.assertTrue((pkg_dir / "py.typed").is_file(), "缺少 PEP 561 py.typed 标记")

    def test_detect_suspects_and_render_markdown(self):
        items = [
            {
                "type": "text",
                "text": "这是一段很长的正文段落被错误地标成了标题级别而且没有编号特征应该触发伪标题探测。",
                "text_level": 1,
                "page_idx": 0,
                "bbox": [50, 40, 550, 80],
            }
        ]
        suspects = mineru_refine.detect_suspects(items)
        self.assertTrue(any(s["kind"] == "pseudo_heading" for s in suspects))
        md = mineru_refine.render_markdown(items)
        self.assertIn("# 这是一段很长的正文段落", md)

    def test_refine_with_chat_progress_and_dataclass_reply(self):
        items = [
            {
                "type": "text",
                "text": "这是一段很长的正文段落被错误地标成了标题级别而且没有编号特征应该触发伪标题探测。",
                "text_level": 1,
                "page_idx": 0,
                "bbox": [50, 40, 550, 80],
            }
        ]
        progress_events = []

        def mock_chat(messages, tools):
            self.assertIsInstance(messages, list)
            self.assertIsInstance(tools, list)
            user_text = next(m["content"] for m in messages if m["role"] == "user")
            m = re.search(r"item (it_\d+)", user_text)
            self.assertIsNotNone(m)
            item_id = m.group(1)
            return _MockChatReply(
                tool_calls=[
                    {
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "demote",
                            "arguments": json.dumps({"id": item_id, "reason": "正文误标标题"}),
                        },
                    }
                ],
                usage={"promptTokens": 120, "completionTokens": 24},
            )

        res = mineru_refine.refine(
            items,
            concurrency=1,
            chat=mock_chat,
            progress=lambda p: progress_events.append(p),
        )
        self.assertFalse(res["report"]["failOpen"])
        self.assertNotIn("failOpenReason", res["report"])
        self.assertNotIn("text_level", res["items"][0])
        self.assertEqual(res["report"]["opCounts"].get("demote"), 1)
        self.assertEqual(res["report"]["tokenUsage"]["prompt"], 120)
        self.assertEqual(res["report"]["tokenUsage"]["completion"], 24)
        self.assertGreaterEqual(len(progress_events), 2)
        self.assertEqual(progress_events[-1]["worklistRemaining"], 0)

    def test_refine_with_vision_protocol_and_image_dir(self):
        with tempfile.TemporaryDirectory() as tmp:
            img_dir = Path(tmp) / "images"
            img_dir.mkdir()
            png_bytes = b"\x89PNG\r\n\x1a\n" + b"\x00" * 16
            (img_dir / "t1.png").write_bytes(png_bytes)
            (img_dir / "t2.png").write_bytes(png_bytes)

            items = [
                {
                    "type": "table",
                    "table_body": "<table><tr><td>序号</td><td>事项</td></tr><tr><td>1</td><td>启动</td></tr></table>",
                    "table_caption": ["表1 安排"],
                    "img_path": "images/t1.png",
                    "page_idx": 0,
                    "bbox": [50, 100, 550, 800],
                },
                {
                    "type": "table",
                    "table_body": "<table><tr><td>序号</td><td>事项</td></tr><tr><td>2</td><td>收尾</td></tr></table>",
                    "img_path": "images/t2.png",
                    "page_idx": 1,
                    "bbox": [50, 40, 550, 300],
                },
            ]

            class MockVision:
                def judge_split_table(self, img_a: bytes, img_b: bytes):
                    assert img_a == png_bytes and img_b == png_bytes
                    return {
                        "verdict": "merge",
                        "reason": "同表续页",
                        "usage": {"prompt_tokens": 50, "completion_tokens": 10},
                    }

            def fail_chat(_messages, _tools):
                raise RuntimeError("split_table 不应触发文本 chat")

            res = mineru_refine.refine(
                items,
                image_dir=tmp,
                chat=fail_chat,
                vision=MockVision(),
            )
            self.assertFalse(res["report"]["failOpen"])
            self.assertEqual(res["report"]["opCounts"].get("mergeTable"), 1)
            self.assertEqual(len(res["items"]), 1)

    def test_model_config_validation_and_fail_open_reason(self):
        with self.assertRaises(ValueError):
            mineru_refine.refine(
                [],
                model_config={"reasoning": {"model": "gpt-4o", "typoField": 1}},
            )

        items = [
            {
                "type": "text",
                "text": "这是一段很长的正文段落被错误地标成了标题级别而且没有编号特征应该触发伪标题探测。",
                "text_level": 1,
                "page_idx": 0,
                "bbox": [50, 40, 550, 80],
            }
        ]

        def broken_chat(_messages, _tools):
            raise RuntimeError("mock outage")

        res = mineru_refine.refine(items, chat=broken_chat)
        self.assertTrue(res["report"]["failOpen"])
        self.assertIn("mock outage", res["report"].get("failOpenReason", ""))
        self.assertEqual(res["items"], items)

    def test_degrade_garbled_tables_and_clear_cache(self):
        mineru_refine.clear_refine_cache()
        items = [
            {
                "type": "table",
                "table_body": "<table><tr><td>代格</td><td>目择值</td><td>比校方式</td><td>数据来酒</td></tr><tr><td>数更来潭</td><td>楼心</td><td>道术率</td><td>系计数据</td></tr><tr><td>合格军</td><td>提交方式</td><td>测试合格率</td><td>81.36%</td></tr></table>",
                "table_caption": ["表1 绩效指标"],
                "img_path": "images/garbled.jpg",
                "page_idx": 0,
                "bbox": [50, 40, 550, 200],
            }
        ]
        # 0 文本疑点 + 仅开降级兜底：无需 API key 也不 fail-open
        res = mineru_refine.refine(items, degrade_garbled_tables=True)
        self.assertFalse(res["report"]["failOpen"])
        self.assertEqual(res["report"]["tableDegraded"], 1)
        self.assertEqual(res["items"][0]["type"], "image")


if __name__ == "__main__":
    unittest.main()
