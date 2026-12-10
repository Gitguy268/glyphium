"""A small OpenAI-style server for running models from Python. Shared by LvW-harness, usb-llms and
glyphium (keep the copies identical; tests check it).

  python pyengine.py --port 7888 --model model.gguf [--backend llama-cpp|omni|airllm] [--ctx 8192]
                     [--whisper <faster-whisper model folder or name>]

Backends:
  llama-cpp  llama-cpp-python (MIT) runs the GGUF.
  omni       omni.cpp's Python binding (omni_cpp); needs libomni (OMNI_LIB or an omni install).
  airllm     AirLLM (Apache-2.0) runs a Hugging Face folder (safetensors) one layer at a time, so
             models bigger than memory fit; it prefetches the next layer while one runs. On macOS
             it uses MLX and takes Llama-style models only. --model is the folder.
Speech to text, when --whisper is given: faster-whisper (MIT), loaded on the first request.

Endpoints: GET /health, GET /v1/models, POST /v1/chat/completions (stream or not),
POST /v1/audio/transcriptions (multipart "file"). Binds to 127.0.0.1 only.
SPDX-License-Identifier: MIT
"""
import argparse
import io
import json
import os
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ARGS = None
LOCK = threading.Lock()  # one generation at a time, like llama-server with one slot
CHAT = None
THINK_SWITCH = False  # the model's chat template has Qwen3's enable_thinking switch
WHISPER = None


def load_chat():
    global CHAT
    if CHAT is not None or not ARGS.model:
        return CHAT
    if ARGS.backend == "omni":
        import omni_cpp

        model = omni_cpp.Model(ARGS.model, ctx=ARGS.ctx)

        def chat(messages, max_tokens, temperature, stream_cb):
            try:
                return model.run("chat", [messages], on_token=stream_cb, max_tokens=max_tokens, temperature=temperature).text
            except omni_cpp.OmniError as e:
                if e.status == "cancelled":  # the client went away
                    return ""
                raise
    elif ARGS.backend == "airllm":
        from airllm import AutoModel

        model = AutoModel.from_pretrained(ARGS.model, max_seq_len=ARGS.ctx, prefetching=True)
        tok = model.tokenizer

        def chat(messages, max_tokens, temperature, stream_cb):
            if tok.chat_template:
                prompt = tok.apply_chat_template(messages, tokenize=False, add_generation_prompt=True)
            else:
                prompt = "".join(f"{m['role']}: {m['content']}\n" for m in messages) + "assistant: "
            ids = tok(prompt, return_tensors="np")["input_ids"]
            if sys.platform == "darwin":  # AirLLM's MLX model returns the decoded text
                text = model.generate(ids, temperature=temperature, max_new_tokens=max_tokens)
            else:
                import torch

                out = model.generate(torch.tensor(ids).to(model.running_device), max_new_tokens=max_tokens,
                                     do_sample=temperature > 0, temperature=temperature or None)
                text = tok.decode(out[0][ids.shape[1]:])
            # The MLX path doesn't stop at end of turn; cut there. AirLLM can't stream, so the
            # answer arrives as one piece.
            for stop in {tok.eos_token, "<|im_end|>", "<|eot_id|>", "<|endoftext|>"} - {None}:
                text = text.split(stop)[0]
            if stream_cb and text:
                stream_cb(text)
            return text
    else:
        from llama_cpp import Llama

        llm = Llama(model_path=ARGS.model, n_ctx=ARGS.ctx, n_gpu_layers=-1, flash_attn=True, verbose=False)
        global THINK_SWITCH
        THINK_SWITCH = "enable_thinking" in (llm.metadata.get("tokenizer.chat_template") or "")

        def chat(messages, max_tokens, temperature, stream_cb):
            if not stream_cb:
                out = llm.create_chat_completion(messages=messages, max_tokens=max_tokens, temperature=temperature)
                return out["choices"][0]["message"]["content"] or ""
            pieces = []
            for chunk in llm.create_chat_completion(messages=messages, max_tokens=max_tokens, temperature=temperature, stream=True):
                piece = chunk["choices"][0]["delta"].get("content") or ""
                if piece:
                    pieces.append(piece)
                    if stream_cb(piece):
                        break
            return "".join(pieces)
    CHAT = chat
    return CHAT


def load_whisper():
    global WHISPER
    if WHISPER is None:
        from faster_whisper import WhisperModel
        device = "cpu"  # CTranslate2 has no Metal backend; int8 on the CPU is its fast path on a Mac
        WHISPER = WhisperModel(ARGS.whisper, device=device, compute_type="int8")
    return WHISPER


def multipart(content_type, raw):
    """multipart/form-data body -> {field name: bytes}, with the standard library's email parser."""
    from email.parser import BytesParser
    from email.policy import HTTP
    msg = BytesParser(policy=HTTP).parsebytes(b"Content-Type: " + content_type.encode() + b"\r\n\r\n" + raw)
    out = {}
    for part in msg.iter_parts():
        name = part.get_param("name", header="content-disposition")
        if name:
            out[name] = part.get_payload(decode=True) or b""
    return out


class ThinkSplitter:
    """Splits a reply into reasoning (inside <think>...</think>, as Qwen3 and DeepSeek write it) and
    the answer, the way llama-server's reasoning_content does. Works on streamed pieces."""

    def __init__(self):
        self.buf, self.mode = "", "probe"  # probe -> thinking -> answer

    def feed(self, piece):
        """Returns [(kind, text)] with kind "reasoning" or "content"."""
        if self.mode == "answer":
            return [("content", piece)]
        self.buf += piece
        out = []
        if "</think>" in self.buf:
            thought, rest = self.buf.split("</think>", 1)
            thought = thought.replace("<think>", "").strip()
            if thought:
                out.append(("reasoning", thought))
            self.mode, self.buf = "answer", ""
            if rest.lstrip():
                out.append(("content", rest.lstrip()))
            return out
        if self.mode == "probe" and "<think>" not in self.buf and (len(self.buf) > 32 or self.buf.lstrip()[:1] not in ("", "<")):
            self.mode, text, self.buf = "answer", self.buf, ""
            return [("content", text)]
        if "<think>" in self.buf:
            self.mode = "thinking"
        return out

    def finish(self):
        if self.buf and self.mode != "answer":
            kind = "reasoning" if self.mode == "thinking" else "content"
            text, self.buf = self.buf.replace("<think>", ""), ""
            return [(kind, text)] if text.strip() else []
        return []


def pcm16k(data):
    """WAV bytes -> 16 kHz mono float32 samples. faster-whisper takes samples directly, which avoids
    its PyAV decoder (whose API changes between versions). Other formats go to faster-whisper as is."""
    import numpy as np
    import wave
    if data[:4] != b"RIFF":
        return io.BytesIO(data)
    with wave.open(io.BytesIO(data)) as w:
        rate, ch, width = w.getframerate(), w.getnchannels(), w.getsampwidth()
        raw = w.readframes(w.getnframes())
    kind = {1: np.uint8, 2: np.int16, 4: np.int32}[width]
    x = np.frombuffer(raw, kind).astype(np.float32)
    x = (x - 128) / 128 if width == 1 else x / float(2 ** (8 * width - 1))
    x = x.reshape(-1, ch).mean(axis=1)
    if rate != 16000:
        n = int(len(x) * 16000 / rate)
        x = np.interp(np.linspace(0, len(x) - 1, n), np.arange(len(x)), x).astype(np.float32)
    return x


def text_of(content):
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return "".join(p.get("text", "") for p in content if isinstance(p, dict) and p.get("type") == "text")
    return ""


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def reply(self, code, body, ctype="application/json"):
        data = body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path == "/health":
            return self.reply(200, {"status": "ok", "backend": ARGS.backend})
        if self.path == "/v1/models":
            name = os.path.basename(ARGS.model or ARGS.whisper or "none")
            return self.reply(200, {"object": "list", "data": [{"id": name, "object": "model", "owned_by": "local"}]})
        self.reply(404, {"error": {"message": "not found"}})

    def do_POST(self):
        # Like the other local servers: a page from another site may not drive this one.
        origin = self.headers.get("Origin")
        if origin and not origin.startswith(("http://127.0.0.1", "http://localhost")):
            return self.reply(403, {"error": {"message": "cross-origin requests are refused"}})
        n = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(n)
        try:
            if self.path == "/v1/chat/completions":
                return self.chat(json.loads(raw or b"{}"))
            if self.path == "/v1/audio/transcriptions":
                return self.transcribe(raw)
        except Exception as e:  # report, keep serving
            return self.reply(500, {"error": {"message": f"{type(e).__name__}: {e}"}})
        self.reply(404, {"error": {"message": "not found"}})

    def chat(self, body):
        chat = load_chat()
        if chat is None:
            return self.reply(409, {"error": {"message": "no chat model loaded (start with --model)"}})
        messages = [{"role": m.get("role", "user"), "content": text_of(m.get("content"))} for m in body.get("messages", [])]
        # Like llama-server and omni, answer without a thinking phase unless asked ("think": true).
        # llama-cpp-python can't pass template switches, so this uses Qwen3's /no_think soft switch.
        if THINK_SWITCH and not body.get("think") and messages and messages[-1]["role"] == "user":
            messages[-1]["content"] += " /no_think"
        max_tokens = int(body.get("max_tokens") or body.get("max_completion_tokens") or 1024)
        temperature = float(body.get("temperature", 0.7))
        model = os.path.basename(ARGS.model)
        if not body.get("stream"):
            with LOCK:
                text = chat(messages, max_tokens, temperature, None)
            split = ThinkSplitter()
            parts = split.feed(text) + split.finish()
            message = {"role": "assistant", "content": "".join(t for k, t in parts if k == "content")}
            reasoning = "".join(t for k, t in parts if k == "reasoning")
            if reasoning:
                message["reasoning_content"] = reasoning
            return self.reply(200, {"id": "chatcmpl-py", "object": "chat.completion", "created": int(time.time()), "model": model,
                                    "choices": [{"index": 0, "message": message, "finish_reason": "stop"}]})
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()
        gone = []

        def send(delta, finish=None):
            chunk = {"id": "chatcmpl-py", "object": "chat.completion.chunk", "created": int(time.time()), "model": model,
                     "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
            try:
                self.wfile.write(b"data: " + json.dumps(chunk).encode() + b"\n\n")
                self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError):
                gone.append(True)

        send({"role": "assistant", "content": ""})
        split = ThinkSplitter()
        pieces = [0]

        def emit(parts):
            for kind, text in parts:
                send({"reasoning_content": text} if kind == "reasoning" else {"content": text})

        def on_piece(piece):
            pieces[0] += 1
            emit(split.feed(piece))
            return bool(gone)

        with LOCK:
            chat(messages, max_tokens, temperature, on_piece)
        emit(split.finish())
        if not gone:
            send({}, "stop")
            if (body.get("stream_options") or {}).get("include_usage"):
                # One streamed piece is one token for these backends.
                usage = {"prompt_tokens": 0, "completion_tokens": pieces[0], "total_tokens": pieces[0]}
                try:
                    self.wfile.write(b"data: " + json.dumps({"id": "chatcmpl-py", "object": "chat.completion.chunk", "model": model, "choices": [], "usage": usage}).encode() + b"\n\n")
                except (BrokenPipeError, ConnectionResetError):
                    pass
            try:
                self.wfile.write(b"data: [DONE]\n\n")
            except (BrokenPipeError, ConnectionResetError):
                pass
        self.close_connection = True

    def transcribe(self, raw):
        if not ARGS.whisper:
            return self.reply(409, {"error": {"message": "no speech model (start with --whisper)"}})
        fields = multipart(self.headers.get("Content-Type", ""), raw)
        if "file" not in fields:
            return self.reply(400, {"error": {"message": "send the audio as multipart field \"file\""}})
        audio = pcm16k(fields["file"])
        language = (fields.get("language") or b"").decode() or None
        with LOCK:
            segments, info = load_whisper().transcribe(audio, language=language, beam_size=1)
            text = "".join(s.text for s in segments).strip()
        self.reply(200, {"text": text, "language": info.language})


def main():
    global ARGS
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--port", type=int, default=7888)
    ap.add_argument("--model", default="")
    ap.add_argument("--backend", choices=["llama-cpp", "omni", "airllm"], default="llama-cpp")
    ap.add_argument("--ctx", type=int, default=8192)
    ap.add_argument("--whisper", default="")
    ARGS = ap.parse_args()
    if ARGS.model:
        load_chat()  # fail at start, not on the first request
    server = ThreadingHTTPServer(("127.0.0.1", ARGS.port), Handler)
    print(f"pyengine ({ARGS.backend}) on http://127.0.0.1:{ARGS.port}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    sys.exit(main())
