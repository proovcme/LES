#!/usr/bin/env python3
"""
LES v2.2 — Native Apple Silicon MLX GPU Neural Embedder (intfloat/multilingual-e5-small, 384-dim, int8 quantized).
Reads JSON lines from stdin:
  {"mode": "passages", "texts": ["...", ...]}
  {"mode": "query", "text": "..."}
Writes JSON lines to stdout:
  {"dim": 384, "vectors": [[i8, ...], ...]}  (or {"dim": 384, "vector": [i8, ...]})
Zero extra pip packages required: uses mlx, tokenizers, huggingface_hub.
"""

import json
import math
import sys
import warnings

warnings.filterwarnings("ignore")

import mlx.core as mx
import mlx.nn as nn
from huggingface_hub import hf_hub_download
from tokenizers import Tokenizer


class BertEmbeddings(nn.Module):
    def __init__(self, cfg):
        super().__init__()
        self.word_embeddings = nn.Embedding(cfg["vocab_size"], cfg["hidden_size"])
        self.position_embeddings = nn.Embedding(cfg["max_position_embeddings"], cfg["hidden_size"])
        self.token_type_embeddings = nn.Embedding(cfg["type_vocab_size"], cfg["hidden_size"])
        self.LayerNorm = nn.LayerNorm(cfg["hidden_size"], eps=cfg.get("layer_norm_eps", 1e-12))

    def __call__(self, input_ids, token_type_ids=None):
        seq_len = input_ids.shape[1]
        pos_ids = mx.arange(seq_len)[None, :]
        if token_type_ids is None:
            token_type_ids = mx.zeros_like(input_ids)
        x = (
            self.word_embeddings(input_ids)
            + self.position_embeddings(pos_ids)
            + self.token_type_embeddings(token_type_ids)
        )
        return self.LayerNorm(x)


class BertSelfAttention(nn.Module):
    def __init__(self, cfg):
        super().__init__()
        self.num_heads = cfg["num_attention_heads"]
        self.head_dim = cfg["hidden_size"] // self.num_heads
        self.scale = 1.0 / math.sqrt(self.head_dim)
        self.query = nn.Linear(cfg["hidden_size"], cfg["hidden_size"])
        self.key = nn.Linear(cfg["hidden_size"], cfg["hidden_size"])
        self.value = nn.Linear(cfg["hidden_size"], cfg["hidden_size"])

    def __call__(self, x, mask):
        B, L, D = x.shape
        q = self.query(x).reshape(B, L, self.num_heads, self.head_dim).transpose(0, 2, 1, 3)
        k = self.key(x).reshape(B, L, self.num_heads, self.head_dim).transpose(0, 2, 1, 3)
        v = self.value(x).reshape(B, L, self.num_heads, self.head_dim).transpose(0, 2, 1, 3)
        out = mx.fast.scaled_dot_product_attention(q, k, v, scale=self.scale, mask=mask)
        return out.transpose(0, 2, 1, 3).reshape(B, L, D)


class BertLayer(nn.Module):
    def __init__(self, cfg):
        super().__init__()
        self.attention = BertSelfAttention(cfg)
        self.attn_out = nn.Linear(cfg["hidden_size"], cfg["hidden_size"])
        self.attn_norm = nn.LayerNorm(cfg["hidden_size"], eps=cfg.get("layer_norm_eps", 1e-12))
        self.inter = nn.Linear(cfg["hidden_size"], cfg["intermediate_size"])
        self.ff_out = nn.Linear(cfg["intermediate_size"], cfg["hidden_size"])
        self.ff_norm = nn.LayerNorm(cfg["hidden_size"], eps=cfg.get("layer_norm_eps", 1e-12))

    def __call__(self, x, mask):
        a = self.attn_out(self.attention(x, mask))
        x = self.attn_norm(x + a)
        f = self.ff_out(nn.gelu(self.inter(x)))
        return self.ff_norm(x + f)


class BertEncoder(nn.Module):
    def __init__(self, cfg):
        super().__init__()
        self.embeddings = BertEmbeddings(cfg)
        self.layers = [BertLayer(cfg) for _ in range(cfg["num_hidden_layers"])]

    def __call__(self, input_ids, attention_mask):
        # additive mask: 0 for valid, -1e9 for pad
        mask = (1.0 - attention_mask[:, None, None, :].astype(mx.float32)) * -1e9
        x = self.embeddings(input_ids)
        for layer in self.layers:
            x = layer(x, mask)
        # Mean pooling with attention mask
        m = attention_mask[:, :, None].astype(mx.float32)
        pooled = mx.sum(x * m, axis=1) / mx.maximum(mx.sum(m, axis=1), 1e-9)
        # L2 normalize
        norm = mx.sqrt(mx.maximum(mx.sum(pooled * pooled, axis=1, keepdims=True), 1e-12))
        return pooled / norm


def map_hf_weights(raw_weights):
    mapped = {}
    for k, v in raw_weights.items():
        name = k
        if name.startswith("bert."):
            name = name[5:]
        if name.startswith("pooler.") or name.startswith("embeddings.position_ids"):
            continue
        name = name.replace("encoder.layer.", "layers.")
        name = name.replace(".attention.self.", ".attention.")
        name = name.replace(".attention.output.dense.", ".attn_out.")
        name = name.replace(".attention.output.LayerNorm.", ".attn_norm.")
        name = name.replace(".intermediate.dense.", ".inter.")
        name = name.replace(".output.dense.", ".ff_out.")
        name = name.replace(".output.LayerNorm.", ".ff_norm.")
        mapped[name] = v
    return mapped


def load_model(repo_id="intfloat/multilingual-e5-small"):
    cfg_path = hf_hub_download(repo_id, "config.json")
    tok_path = hf_hub_download(repo_id, "tokenizer.json")
    weights_path = hf_hub_download(repo_id, "model.safetensors")

    with open(cfg_path, "r", encoding="utf-8") as f:
        cfg = json.load(f)

    tokenizer = Tokenizer.from_file(tok_path)
    tokenizer.enable_truncation(max_length=128)
    tokenizer.enable_padding(pad_id=cfg.get("pad_token_id", 0), pad_token="<pad>")

    model = BertEncoder(cfg)
    raw = mx.load(weights_path)
    mapped = map_hf_weights(raw)
    model.load_weights(list(mapped.items()), strict=False)
    mx.eval(model.parameters())
    return model, tokenizer, cfg["hidden_size"]


def encode_batch(model, tokenizer, texts, batch_size=64):
    all_vecs = []
    for i in range(0, len(texts), batch_size):
        chunk = texts[i : i + batch_size]
        encs = tokenizer.encode_batch(chunk)
        ids = mx.array([e.ids for e in encs], dtype=mx.int32)
        mask = mx.array([e.attention_mask for e in encs], dtype=mx.int32)
        embs = model(ids, mask)
        # Quantize L2-normalized float32 [-1, 1] -> int8 [-127, 127]
        q = mx.clip(mx.round(embs * 127.0), -127, 127).astype(mx.int8)
        mx.eval(q)
        all_vecs.extend(q.tolist())
    return all_vecs


def main():
    model, tokenizer, dim = load_model()
    print(json.dumps({"ready": True, "dim": dim, "model": "intfloat/multilingual-e5-small"}), flush=True)

    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
            mode = req.get("mode", "query")
            if mode == "query":
                txt = "query: " + str(req.get("text", ""))
                vec = encode_batch(model, tokenizer, [txt], batch_size=1)[0]
                print(json.dumps({"dim": dim, "vector": vec}), flush=True)
            else:
                raw_texts = req.get("texts", [])
                prefixed = ["passage: " + str(t) for t in raw_texts]
                vecs = encode_batch(model, tokenizer, prefixed, batch_size=64)
                print(json.dumps({"dim": dim, "vectors": vecs}), flush=True)
        except Exception as e:
            print(json.dumps({"error": str(e)}), flush=True)


if __name__ == "__main__":
    main()
