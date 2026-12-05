#!/usr/bin/env python3
"""
LES Forest — Native Apple Silicon MLX GPU Neural Embedder (int8 quantized).
Default: mlx-community/bge-m3-mlx-fp16 (1024-dim BAAI/bge-m3, unified with LES RAG).
Also supports deepvk/USER-bge-m3 (1024-dim), intfloat/multilingual-e5-base (768-dim),
intfloat/multilingual-e5-large (1024-dim), and intfloat/multilingual-e5-small (384-dim).
Configure model via LES_EMBED_MODEL env var.
"""

import json
import math
import os
import sys
import warnings

warnings.filterwarnings("ignore")

import mlx.core as mx
import mlx.nn as nn
from huggingface_hub import hf_hub_download
from tokenizers import Tokenizer


class TransformerEmbeddings(nn.Module):
    def __init__(self, cfg):
        super().__init__()
        self.model_type = cfg.get("model_type", "bert")
        self.pad_token_id = cfg.get("pad_token_id", 0)
        self.word_embeddings = nn.Embedding(cfg["vocab_size"], cfg["hidden_size"])
        self.position_embeddings = nn.Embedding(cfg["max_position_embeddings"], cfg["hidden_size"])
        self.token_type_embeddings = nn.Embedding(cfg.get("type_vocab_size", 2), cfg["hidden_size"])
        self.LayerNorm = nn.LayerNorm(cfg["hidden_size"], eps=cfg.get("layer_norm_eps", 1e-12))

    def __call__(self, input_ids, attention_mask):
        if self.model_type in ("xlm-roberta", "roberta"):
            # RoBERTa / XLM-R positions start at pad_token_id + 1 for non-pad tokens
            pos_ids = mx.cumsum(attention_mask, axis=1) * attention_mask + self.pad_token_id
            pos_ids = mx.minimum(pos_ids, self.position_embeddings.weight.shape[0] - 1)
        else:
            seq_len = input_ids.shape[1]
            pos_ids = mx.arange(seq_len)[None, :]
        token_type_ids = mx.zeros_like(input_ids)
        x = (
            self.word_embeddings(input_ids)
            + self.position_embeddings(pos_ids)
            + self.token_type_embeddings(token_type_ids)
        )
        return self.LayerNorm(x)


class SelfAttention(nn.Module):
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


class EncoderLayer(nn.Module):
    def __init__(self, cfg):
        super().__init__()
        self.attention = SelfAttention(cfg)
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


class Encoder(nn.Module):
    def __init__(self, cfg, pooling="cls"):
        super().__init__()
        self.pooling = pooling
        self.embeddings = TransformerEmbeddings(cfg)
        self.layers = [EncoderLayer(cfg) for _ in range(cfg["num_hidden_layers"])]

    def __call__(self, input_ids, attention_mask):
        x = self.embeddings(input_ids, attention_mask)
        mask = ((1.0 - attention_mask[:, None, None, :].astype(mx.float32)) * -1e4).astype(x.dtype)
        for layer in self.layers:
            x = layer(x, mask)
        if self.pooling == "cls":
            pooled = x[:, 0, :].astype(mx.float32)
        else:
            m = attention_mask[:, :, None].astype(mx.float32)
            pooled = mx.sum(x.astype(mx.float32) * m, axis=1) / mx.maximum(mx.sum(m, axis=1), 1e-9)
        norm = mx.sqrt(mx.maximum(mx.sum(pooled * pooled, axis=1, keepdims=True), 1e-12))
        return pooled / norm


def map_hf_weights(raw_weights):
    mapped = {}
    for k, v in raw_weights.items():
        name = k
        for pref in ("model.", "bert.", "roberta.", "xlm_roberta."):
            if name.startswith(pref):
                name = name[len(pref):]
        if (
            name.startswith("pooler.")
            or name.startswith("embeddings.position_ids")
            or name.startswith("colbert_linear.")
            or name.startswith("sparse_linear.")
        ):
            continue
        name = name.replace("encoder.layer.", "layers.")
        name = name.replace("encoder.layers.", "layers.")
        name = name.replace(".attention.self.", ".attention.")
        name = name.replace(".attention.output.dense.", ".attn_out.")
        name = name.replace(".attention.output.LayerNorm.", ".attn_norm.")
        name = name.replace(".intermediate.dense.", ".inter.")
        name = name.replace(".output.dense.", ".ff_out.")
        name = name.replace(".output.LayerNorm.", ".ff_norm.")
        mapped[name] = v
    return mapped


def load_model():
    repo_id = os.environ.get("LES_EMBED_MODEL", "mlx-community/bge-m3-mlx-fp16")
    cfg_path = hf_hub_download(repo_id, "config.json")
    tok_path = hf_hub_download(repo_id, "tokenizer.json")
    weights_path = hf_hub_download(repo_id, "model.safetensors")

    with open(cfg_path, "r", encoding="utf-8") as f:
        cfg = json.load(f)

    low_repo = repo_id.lower()
    use_e5_prefix = "e5" in low_repo
    pooling = "mean" if use_e5_prefix else "cls"

    pad_id = cfg.get("pad_token_id", 1 if cfg.get("model_type") in ("xlm-roberta", "roberta") else 0)
    tokenizer = Tokenizer.from_file(tok_path)
    tokenizer.enable_truncation(max_length=256)
    tokenizer.enable_padding(pad_id=pad_id, pad_token="<pad>")

    model = Encoder(cfg, pooling=pooling)
    raw = mx.load(weights_path)
    mapped = map_hf_weights(raw)
    model.load_weights(list(mapped.items()), strict=False)
    mx.eval(model.parameters())
    return model, tokenizer, cfg["hidden_size"], repo_id, use_e5_prefix


def encode_batch(model, tokenizer, texts, batch_size=32):
    all_vecs = []
    for i in range(0, len(texts), batch_size):
        chunk = texts[i : i + batch_size]
        encs = tokenizer.encode_batch(chunk)
        ids = mx.array([e.ids for e in encs], dtype=mx.int32)
        mask = mx.array([e.attention_mask for e in encs], dtype=mx.int32)
        embs = model(ids, mask)
        q = mx.clip(mx.round(embs * 127.0), -127, 127).astype(mx.int8)
        mx.eval(q)
        all_vecs.extend(q.tolist())
    return all_vecs


def main():
    model, tokenizer, dim, repo_id, use_e5_prefix = load_model()
    print(json.dumps({"ready": True, "dim": dim, "model": repo_id}), flush=True)

    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
            mode = req.get("mode", "query")
            if mode == "query":
                raw_q = str(req.get("text", ""))
                txt = ("query: " + raw_q) if use_e5_prefix else raw_q
                vec = encode_batch(model, tokenizer, [txt], batch_size=1)[0]
                print(json.dumps({"dim": dim, "vector": vec}), flush=True)
            else:
                raw_texts = req.get("texts", [])
                texts = [("passage: " + str(t)) if use_e5_prefix else str(t) for t in raw_texts]
                vecs = encode_batch(model, tokenizer, texts, batch_size=32)
                print(json.dumps({"dim": dim, "vectors": vecs}), flush=True)
        except Exception as e:
            print(json.dumps({"error": str(e)}), flush=True)


if __name__ == "__main__":
    main()
