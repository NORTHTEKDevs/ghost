"""Any OpenAI-compatible model (OpenAI, OpenRouter, Ollama, LM Studio) driving a session."""
import json
import os
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))
sys.path.insert(0, HERE)

from openai_brain import OpenAIBrain, is_local, parse_model, to_openai, to_openai_tools  # noqa: E402
from test_agent import APPROVE, GOOD_CHECK, calls, ghost, make  # noqa: E402,F401

import agent  # noqa: E402


class FakeLLM:
    """A Chat Completions server that streams scripted tool calls, split into fragments like real servers do."""

    def __init__(self, replies, reject_images=False):
        self.replies, self.requests, self.reject_images = list(replies), [], reject_images
        outer = self

        class H(BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                outer.requests.append({"body": body, "auth": self.headers.get("Authorization")})
                if outer.reject_images and "image_url" in json.dumps(body):
                    msg = b'{"error":{"message":"this model does not support images"}}'
                    self.send_response(400)
                    self.send_header("Content-Length", str(len(msg)))
                    self.end_headers()
                    self.wfile.write(msg)
                    return
                reply = outer.replies.pop(0)
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()

                def send(obj):
                    self.wfile.write(b"data: " + json.dumps(obj).encode() + b"\n\n")
                    self.wfile.flush()

                if reply.get("text"):
                    for piece in (reply["text"][:5], reply["text"][5:]):
                        send({"choices": [{"index": 0, "delta": {"content": piece}}]})
                for i, (name, args) in enumerate(reply.get("calls", [])):
                    raw = json.dumps(args) if not isinstance(args, str) else args
                    send({"choices": [{"index": 0, "delta": {"tool_calls": [
                        {"index": i, "id": f"call{i}", "type": "function", "function": {"name": name, "arguments": raw[:7]}}]}}]})
                    send({"choices": [{"index": 0, "delta": {"tool_calls": [
                        {"index": i, "function": {"arguments": raw[7:]}}]}}]})
                send({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls" if reply.get("calls") else "stop"}]})
                send({"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 9}})
                self.wfile.write(b"data: [DONE]\n\n")

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), H)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}/v1"

    def close(self):
        self.server.shutdown()


@pytest.fixture
def llm():
    servers = []

    def start(replies, **kw):
        servers.append(FakeLLM(replies, **kw))
        return servers[-1]

    yield start
    for s in servers:
        s.close()


def test_model_specs():
    assert parse_model("claude-sonnet-4-6") == ("anthropic", "claude-sonnet-4-6")
    assert parse_model("ollama:qwen3:8b") == ("ollama", "qwen3:8b")
    assert parse_model("openrouter:openai/gpt-5") == ("openrouter", "openai/gpt-5")
    assert parse_model("qwen3:8b") == ("anthropic", "qwen3:8b")  # unknown prefix is not a provider
    assert is_local("ollama:qwen3:8b") and not is_local("openai:gpt-5") and not is_local("claude-haiku-4-5")


def test_a_local_model_never_pairs_with_the_cloud_fast_model():
    assert agent.pick_fast_model("claude-sonnet-4-6", None) == agent.DEFAULT_FAST_MODEL
    assert agent.pick_fast_model("ollama:qwen3:8b", None) == "none"
    assert agent.pick_fast_model("ollama:qwen3:8b", "ollama:qwen3:1.7b") == "ollama:qwen3:1.7b"


def test_history_translation_keeps_tool_pairs_and_moves_images_to_a_user_turn():
    img = {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
    msgs = to_openai([{"type": "text", "text": "be careful", "cache_control": {"type": "ephemeral"}}], [
        {"role": "user", "content": "Approve INV-2041"},
        {"role": "assistant", "content": [{"type": "text", "text": "Looking."},
                                          {"type": "tool_use", "id": "a", "name": "ghost_see", "input": {"window": "X"}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "a", "content": [{"type": "text", "text": "ok"}, img]},
                                     {"type": "text", "text": "use the second row"}]},
        {"role": "assistant", "content": [{"type": "tool_use", "id": "b", "name": "ghost_act", "input": {}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "b", "is_error": True, "content": "no such control"}]},
    ])
    assert msgs[0] == {"role": "system", "content": "be careful"}
    assert msgs[2]["tool_calls"][0]["function"] == {"name": "ghost_see", "arguments": '{"window": "X"}'}
    assert msgs[3] == {"role": "tool", "tool_call_id": "a", "content": "ok"}
    assert msgs[4]["role"] == "user" and msgs[4]["content"][1]["image_url"]["url"] == "data:image/png;base64,AAAA"
    assert msgs[4]["content"][-1] == {"type": "text", "text": "use the second row"}
    assert msgs[6] == {"role": "tool", "tool_call_id": "b", "content": "ERROR: no such control"}
    t = to_openai_tools([{"name": "ghost_see", "description": "d", "input_schema": {"type": "object"}}])
    assert t == [{"type": "function", "function": {"name": "ghost_see", "description": "d", "parameters": {"type": "object"}}}]


def test_an_openai_compatible_model_completes_a_verified_task(ghost, llm, monkeypatch):
    monkeypatch.delenv("GHOST_AGENT_API_KEY", raising=False)
    srv = llm([
        {"text": "Clicking Approve.", "calls": [("ghost_act", APPROVE["input"])]},
        {"calls": [("finish", {"summary": "Approved INV-2041", "checks": GOOD_CHECK})]},
    ])
    brain = OpenAIBrain("ollama:qwen3:8b", base_url=srv.url)
    s, _, _, out = make(ghost, brain)
    o = s.run_task("Approve the invoice")
    assert o.status == "verified"
    assert any(c.get("call") == "ghost_act" for c in calls(ghost))
    first, second = srv.requests[0]["body"], srv.requests[1]["body"]
    assert first["model"] == "qwen3:8b" and first["stream"] is True and srv.requests[0]["auth"] is None
    assert {t["function"]["name"] for t in first["tools"]} >= {"ghost_act", "finish"}
    assert [m["role"] for m in second["messages"][-2:]] == ["assistant", "tool"]  # the tool result went back paired
    assert "Clicking Approve." in "".join(out.buf)


def test_broken_json_from_a_small_model_becomes_a_correctable_tool_error(ghost, llm):
    srv = llm([
        {"calls": [("ghost_act", '{"window": "Invoice Editor", "name": ')]},
        {"calls": [("give_up", {"reason": "done"})]},
    ])
    s, _, _, _ = make(ghost, OpenAIBrain("local:any", base_url=srv.url))
    o = s.run_task("Approve the invoice")
    assert o.status == "gave_up"
    tool_msgs = [m for m in srv.requests[1]["body"]["messages"] if m["role"] == "tool"]
    assert tool_msgs and tool_msgs[-1]["content"].startswith("ERROR: not run: the arguments were not valid JSON")
    assert not any(c.get("call") == "ghost_act" for c in calls(ghost))


def test_cloud_providers_need_a_key(monkeypatch):
    for k in ("OPENAI_API_KEY", "GHOST_AGENT_API_KEY", "GHOST_AGENT_BASE_URL"):
        monkeypatch.delenv(k, raising=False)
    with pytest.raises(RuntimeError, match="OPENAI_API_KEY"):
        OpenAIBrain("openai:gpt-5")
    monkeypatch.setenv("OPENAI_API_KEY", "sk-test")
    assert OpenAIBrain("openai:gpt-5").api_key == "sk-test"


def test_a_text_only_model_that_refuses_images_keeps_working_without_them(llm):
    import threading as th

    srv = llm([{"calls": [("give_up", {"reason": "ok"})]}], reject_images=True)
    brain = OpenAIBrain("ollama:text-only", base_url=srv.url)
    img = {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
    hist = [{"role": "user", "content": "look"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "a", "name": "ghost_screenshot", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "a", "content": [img]}]}]
    t = brain.turn("sys", hist, [], lambda _: None, th.Event())
    assert t.content[0]["name"] == "give_up" and brain.images is False
    assert len(srv.requests) == 2 and "image_url" not in json.dumps(srv.requests[1]["body"])


def test_local_models_get_the_lean_desktop_toolset(ghost):
    from controller import LEAN_TOOLS

    assert agent.default_toolset("ollama:qwen2.5:3b") == "lean"
    assert agent.default_toolset("claude-sonnet-4-6") == "core"
    s, _, _, _ = make(ghost, [], toolset="lean")
    names = {t["name"] for t in s.tools}
    assert not any(n.startswith(("ghost_tab_", "ghost_browser_")) for n in names)
    assert {n for n in names if n.startswith("ghost_")} <= LEAN_TOOLS and "finish" in names
    assert any("text_input" in b["text"] for b in s.system)  # the call shapes small models get wrong
    s2, _, _, _ = make(ghost, [], toolset="core")
    assert not any("Exact call shapes" in b["text"] for b in s2.system)


def test_model_timeout_can_be_raised_for_slow_hardware(monkeypatch):
    from openai_brain import OpenAIBrain
    assert OpenAIBrain("ollama:qwen2.5:3b").timeout == 600
    monkeypatch.setenv("GHOST_AGENT_MODEL_TIMEOUT", "1800")
    assert OpenAIBrain("ollama:qwen2.5:3b").timeout == 1800
    assert OpenAIBrain("ollama:qwen2.5:3b", timeout=5).timeout == 5
