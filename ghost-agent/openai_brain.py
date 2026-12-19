"""A model turn over any OpenAI-compatible Chat Completions API.

That covers OpenAI itself, OpenRouter, and local servers such as Ollama,
LM Studio, llama.cpp and vLLM, so ghost-agent can run with no cloud model at
all. Standard library only.

The session speaks Anthropic-style content blocks internally (text, tool_use,
tool_result, image). This module translates them on the way out and back, so
the controller does not know which vendor it is talking to.
"""
from __future__ import annotations

import json
import os
import time
import urllib.error
import urllib.request

# provider prefix -> (default base URL, env var holding the key, key required)
PROVIDERS = {
    "openai": ("https://api.openai.com/v1", "OPENAI_API_KEY", True),
    "openrouter": ("https://openrouter.ai/api/v1", "OPENROUTER_API_KEY", True),
    "ollama": ("http://localhost:11434/v1", "", False),
    "lmstudio": ("http://localhost:1234/v1", "", False),
    "local": ("http://localhost:8080/v1", "", False),  # llama.cpp server, vLLM, ...
}


def parse_model(spec: str) -> tuple[str, str]:
    """'ollama:qwen3:8b' -> ('ollama', 'qwen3:8b'). No known prefix -> Anthropic."""
    head, sep, rest = spec.partition(":")
    if sep and head.lower() in PROVIDERS | {"anthropic": None}:
        return head.lower(), rest
    return "anthropic", spec


def is_local(spec: str) -> bool:
    provider, _ = parse_model(spec)
    if provider in ("ollama", "lmstudio", "local"):
        base = os.environ.get("GHOST_AGENT_BASE_URL", PROVIDERS[provider][0])
        return "localhost" in base or "127.0.0.1" in base
    return False


def _text_of(content) -> str:
    if isinstance(content, str):
        return content
    return "\n".join(c.get("text", "") for c in content or [] if c.get("type") == "text")


def _image_part(block: dict) -> dict:
    src = block["source"]
    return {"type": "image_url", "image_url": {"url": f"data:{src['media_type']};base64,{src['data']}"}}


def _strip_images(msgs: list[dict]) -> list[dict]:
    out = []
    for m in msgs:
        if isinstance(m.get("content"), list):
            parts = [p for p in m["content"] if p.get("type") != "image_url"]
            parts = [p for p in parts if not p.get("text", "").startswith("Image returned by tool call")]
            m = {**m, "content": "\n".join(p.get("text", "") for p in parts) or "(image omitted: text-only model)"}
        out.append(m)
    return out


def to_openai(system: list[dict] | str, messages: list[dict]) -> list[dict]:
    """Anthropic-style history -> Chat Completions messages.

    Tool messages can carry only text, so screenshots returned by a tool are
    sent in a user message right after the tool results, labelled with the
    call they came from.
    """
    out: list[dict] = [{"role": "system", "content": _text_of(system)}]
    for m in messages:
        content = m["content"]
        if isinstance(content, str):
            out.append({"role": m["role"], "content": content})
            continue
        if m["role"] == "assistant":
            msg: dict = {"role": "assistant", "content": _text_of(content) or None}
            calls = [{"id": b["id"], "type": "function",
                      "function": {"name": b["name"], "arguments": json.dumps(b.get("input") or {})}}
                     for b in content if b.get("type") == "tool_use"]
            if calls:
                msg["tool_calls"] = calls
            out.append(msg)
            continue
        user_parts: list[dict] = []
        for b in content:
            kind = b.get("type")
            if kind == "tool_result":
                inner = b.get("content")
                text = _text_of(inner) or ("(error)" if b.get("is_error") else "(done)")
                if b.get("is_error"):
                    text = "ERROR: " + text
                out.append({"role": "tool", "tool_call_id": b["tool_use_id"], "content": text})
                for c in inner if isinstance(inner, list) else []:
                    if c.get("type") == "image":
                        user_parts += [{"type": "text", "text": f"Image returned by tool call {b['tool_use_id']}:"},
                                       _image_part(c)]
            elif kind == "text":
                user_parts.append({"type": "text", "text": b["text"]})
            elif kind == "image":
                user_parts.append(_image_part(b))
        if user_parts:
            if all(p["type"] == "text" for p in user_parts):
                out.append({"role": "user", "content": "\n".join(p["text"] for p in user_parts)})
            else:
                out.append({"role": "user", "content": user_parts})
    return out


def to_openai_tools(tools: list[dict]) -> list[dict]:
    return [{"type": "function", "function": {
        "name": t["name"], "description": t.get("description", "")[:1024],
        "parameters": t.get("input_schema") or {"type": "object", "properties": {}}}} for t in tools]


def _decode_args(raw: str) -> dict:
    try:
        v = json.loads(raw) if raw.strip() else {}
        return v if isinstance(v, dict) else {"value": v}
    except json.JSONDecodeError:
        # Small local models sometimes emit broken JSON. Pass it on so the tool
        # call fails with a clear error the model can correct, not a crash here.
        return {"_unparsed_arguments": raw[:2000]}


class OpenAIBrain:
    """Streams one turn from a Chat Completions endpoint, abandoning it on cancel."""

    def __init__(self, spec: str, max_tokens: int = 2048, base_url: str | None = None,
                 api_key: str | None = None, timeout: float | None = None):
        from controller import Turn  # local import: controller imports this module lazily

        self._Turn = Turn
        provider, self.model = parse_model(spec)
        if provider == "anthropic":
            raise ValueError(f"{spec} is an Anthropic model; use AnthropicBrain")
        default_base, key_env, needs_key = PROVIDERS[provider]
        self.base_url = (base_url or os.environ.get("GHOST_AGENT_BASE_URL") or default_base).rstrip("/")
        self.api_key = api_key or os.environ.get("GHOST_AGENT_API_KEY") or (os.environ.get(key_env) if key_env else "")
        if needs_key and not self.api_key and not base_url and not os.environ.get("GHOST_AGENT_BASE_URL"):
            raise RuntimeError(f"Set {key_env} to use {spec}")
        # A local model on a slow CPU can take many minutes to read the first prompt.
        timeout = timeout if timeout is not None else float(os.environ.get("GHOST_AGENT_MODEL_TIMEOUT", "600"))
        self.provider, self.max_tokens, self.timeout = provider, max_tokens, timeout
        self.spec = spec
        # Text-only local models reject images. The first refusal switches
        # screenshots off for this model; Ghost's accessibility text remains.
        self.images = os.environ.get("GHOST_AGENT_IMAGES", "1") != "0"

    def _request(self, body: dict) -> urllib.request.Request:
        headers = {"Content-Type": "application/json", "Accept": "text/event-stream"}
        if self.api_key:
            headers["Authorization"] = f"Bearer {self.api_key}"
        return urllib.request.Request(f"{self.base_url}/chat/completions", data=json.dumps(body).encode(),
                                      headers=headers, method="POST")

    def turn(self, system, messages, tools, on_text, cancel):
        t0 = time.perf_counter()
        first: float | None = None
        msgs = to_openai(system, messages)
        body = {"model": self.model, "messages": msgs if self.images else _strip_images(msgs), "stream": True,
                "max_tokens": self.max_tokens, "stream_options": {"include_usage": True}}
        if tools:
            body["tools"] = to_openai_tools(tools)
        text, calls, finish, usage = [], {}, None, {}
        try:
            resp = urllib.request.urlopen(self._request(body), timeout=self.timeout)
        except urllib.error.HTTPError as e:
            detail = e.read()[:500].decode(errors="replace")
            has_images = any(isinstance(m.get("content"), list) for m in body["messages"])
            if e.code in (400, 404, 415, 422, 500) and self.images and has_images and "image" in detail.lower():
                self.images = False
                return self.turn(system, messages, tools, on_text, cancel)
            raise RuntimeError(f"{self.spec}: HTTP {e.code} {detail}") from None
        with resp:
            for raw in resp:
                if cancel.is_set():
                    return self._Turn([], "cancelled", first, (time.perf_counter() - t0) * 1000, cancelled=True,
                                      model=self.spec)
                line = raw.decode("utf-8", errors="replace").strip()
                if not line.startswith("data:"):
                    continue
                data = line[5:].strip()
                if data == "[DONE]":
                    break
                try:
                    chunk = json.loads(data)
                except json.JSONDecodeError:
                    continue
                if chunk.get("usage"):
                    u = chunk["usage"]
                    usage = {"input_tokens": u.get("prompt_tokens"), "output_tokens": u.get("completion_tokens")}
                for choice in chunk.get("choices") or []:
                    delta = choice.get("delta") or {}
                    if first is None and (delta.get("content") or delta.get("tool_calls")):
                        first = (time.perf_counter() - t0) * 1000
                    if delta.get("content"):
                        text.append(delta["content"])
                        on_text(delta["content"])
                    for tc in delta.get("tool_calls") or []:
                        slot = calls.setdefault(tc.get("index", len(calls)), {"id": "", "name": "", "args": ""})
                        slot["id"] = tc.get("id") or slot["id"]
                        fn = tc.get("function") or {}
                        slot["name"] += fn.get("name") or ""
                        slot["args"] += fn.get("arguments") or ""
                    finish = choice.get("finish_reason") or finish
        content: list[dict] = []
        if "".join(text).strip():
            content.append({"type": "text", "text": "".join(text)})
        for i, c in sorted(calls.items()):
            if c["name"]:
                content.append({"type": "tool_use", "id": c["id"] or f"call_{int(t0 * 1000)}_{i}",
                                "name": c["name"], "input": _decode_args(c["args"])})
        stop = "tool_use" if any(b["type"] == "tool_use" for b in content) else (
            "max_tokens" if finish == "length" else "end_turn")
        return self._Turn(content, stop, first, (time.perf_counter() - t0) * 1000, usage=usage, model=self.spec)


def make_brain(spec: str, max_tokens: int = 2048):
    """The right brain for a model spec: 'claude-sonnet-4-6', 'openai:gpt-5', 'ollama:qwen3:8b', ..."""
    provider, model = parse_model(spec)
    if provider == "anthropic":
        from controller import AnthropicBrain

        return AnthropicBrain(model, max_tokens=max_tokens)
    return OpenAIBrain(spec, max_tokens=max_tokens)
