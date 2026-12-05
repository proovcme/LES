#!/usr/bin/env python3
"""
LES Forest — Local LLM Topic Namer & AI Summarizer.
- macOS Apple Silicon: uses MLX model (default: mlx-community/Qwen3-4B-4bit) via mlx_lm.
- Windows / Linux / Remote: set LES_LLM_API_URL (OpenAI-compatible /v1/chat/completions) & LES_LLM_MODEL.

Reads JSON lines from stdin:
  {"cmd": "label_topics", "clusters": [{"id": "sem_0", "samples": ["file1 — snippet", ...]}, ...]}
  {"cmd": "summarize", "name": "...", "rel_path": "...", "ext": "...", "text": "..."}
Writes JSON lines to stdout.
"""

import json
import os
import re
import sys
import urllib.request
import warnings

warnings.filterwarnings("ignore")

_MLX_MODEL = None
_MLX_TOKENIZER = None


def strip_thinking(text: str) -> str:
    # Remove Qwen3 <think>...</think> reasoning blocks cleanly
    cleaned = re.sub(r"<think>.*?</think>", "", text, flags=re.DOTALL)
    # If unclosed <think>, drop everything after it
    if "<think>" in cleaned:
        cleaned = cleaned.split("<think>")[0]
    return cleaned.strip()


def generate_text(system_prompt: str, user_prompt: str, max_tokens: int = 256) -> str:
    api_url = os.environ.get("LES_LLM_API_URL", "").strip().rstrip("/")
    if api_url:
        model_name = os.environ.get("LES_LLM_MODEL", "local")
        payload = json.dumps({
            "model": model_name,
            "messages": [
                {"role": "system", "content": system_prompt},
                {"role": "user", "content": user_prompt},
            ],
            "max_tokens": max_tokens,
            "temperature": 0.2,
        }).encode("utf-8")
        req = urllib.request.Request(
            f"{api_url}/v1/chat/completions",
            data=payload,
            headers={"Content-Type": "application/json"},
        )
        with urllib.request.urlopen(req, timeout=60) as resp:
            data = json.loads(resp.read().decode("utf-8"))
            return strip_thinking(data["choices"][0]["message"]["content"])

    global _MLX_MODEL, _MLX_TOKENIZER
    from mlx_lm import generate, load

    if _MLX_MODEL is None:
        repo = os.environ.get("LES_LLM_MODEL", "mlx-community/Qwen3-4B-4bit")
        _MLX_MODEL, _MLX_TOKENIZER = load(repo)

    messages = [
        {"role": "system", "content": system_prompt},
        {"role": "user", "content": user_prompt},
    ]
    if hasattr(_MLX_TOKENIZER, "apply_chat_template"):
        try:
            prompt = _MLX_TOKENIZER.apply_chat_template(
                messages, tokenize=False, add_generation_prompt=True, enable_thinking=False
            )
        except TypeError:
            prompt = _MLX_TOKENIZER.apply_chat_template(
                messages, tokenize=False, add_generation_prompt=True
            )
    else:
        prompt = f"{system_prompt}\n\n{user_prompt}\n\nОтвет:"

    out = generate(_MLX_MODEL, _MLX_TOKENIZER, prompt=prompt, max_tokens=max_tokens, verbose=False)
    return strip_thinking(out)


def handle_label_topics(clusters):
    lines = []
    valid_ids = {str(c["id"]) for c in clusters}
    for c in clusters:
        samples = "; ".join(str(s)[:110] for s in c.get("samples", [])[:10])
        lines.append(f"{c['id']}: {samples}")
    user_prompt = (
        "Ниже даны группы файлов пользователя с идентификаторами (sem_0, sem_1, ...).\n"
        "Для КАЖДОГО идентификатора придумай короткое понятное русское название темы (2–4 слова, без кавычек).\n"
        "Ответь СТРОГО по одной строке на группу в формате:\n"
        "sem_0 = Сметы и калькуляции\n"
        "sem_1 = Архитектурные чертежи\n\n"
        + "\n".join(lines)
    )
    raw = generate_text(
        "Ты помощник файлового поисковика ЛЕС. Отвечай строго строками вида 'ID = Название темы' без пояснений.",
        user_prompt,
        max_tokens=320,
    )
    labels = {}
    for line in raw.splitlines():
        line = line.strip().lstrip("-*• ")
        if "=" in line:
            k, v = line.split("=", 1)
        elif ":" in line:
            k, v = line.split(":", 1)
        else:
            continue
        k = k.strip().strip('"').strip("'").strip("`")
        v = v.strip().strip('"').strip("'").strip("`").rstrip(".,;")
        if k in valid_ids and v:
            labels[k] = v[:48]
    return {"labels": labels}


def handle_summarize(req):
    name = req.get("name", "")
    rel_path = req.get("rel_path", "")
    ext = req.get("ext", "")
    text = str(req.get("text", ""))[:3500]
    user_prompt = (
        f"Файл: {name}\nПуть: {rel_path}\nФормат: {ext}\n\n"
        f"Фрагмент содержимого:\n{text}\n\n"
        "Напиши краткое, точное русское саммари этого файла в 1–2 предложения (до 190 символов): о чём файл и что в нём главное."
    )
    summary = generate_text(
        "Ты лаконичный аналитик документов. Отвечай только текстом саммари на русском, без вводных слов вроде 'Этот файл содержит'.",
        user_prompt,
        max_tokens=120,
    )
    summary = " ".join(summary.split())
    return {"summary": summary[:260]}


def handle_ask_file(req):
    name = req.get("name", "")
    rel_path = req.get("rel_path", "")
    question = str(req.get("question", "")).strip()
    passages = req.get("passages", [])
    ctx_blocks = []
    for p in passages[:6]:
        idx = p.get("index", 1)
        loc = p.get("locator", "")
        txt = str(p.get("text", ""))[:1200]
        ctx_blocks.append(f"[{idx}] ({loc}):\n{txt}")
    user_prompt = (
        f"Документ: {name} ({rel_path})\n\n"
        f"Проверенные фрагменты документа:\n" + "\n\n".join(ctx_blocks) + "\n\n"
        f"Вопрос пользователя: {question}\n\n"
        "Ответь на русском языке строго по приведённым фрагментам. "
        "Указывай номера источников в квадратных скобках [1], [2]. "
        "Если ответа нет во фрагментах — прямо скажи об этом."
    )
    answer = generate_text(
        "Ты точный ассистент анализа документов ЛЕС. Опирайся только на данные фрагменты, ставь ссылки [1], [2], не выдумывай фактов.",
        user_prompt,
        max_tokens=360,
    )
    return {"answer": answer.strip()}


def main():
    print(json.dumps({"ready": True}), flush=True)
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
            cmd = req.get("cmd", "")
            if cmd == "label_topics":
                res = handle_label_topics(req.get("clusters", []))
            elif cmd == "summarize":
                res = handle_summarize(req)
            elif cmd == "ask_file":
                res = handle_ask_file(req)
            else:
                res = {"error": f"unknown cmd: {cmd}"}
            print(json.dumps(res, ensure_ascii=False), flush=True)
        except Exception as e:
            print(json.dumps({"error": str(e)}, ensure_ascii=False), flush=True)


if __name__ == "__main__":
    main()
