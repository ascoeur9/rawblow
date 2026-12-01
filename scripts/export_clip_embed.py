#!/usr/bin/env python3
"""개인화 컬링용 CLIP 이미지 임베딩 모델과 콜드스타트 프라이어를 export한다.

라이선스: OpenAI CLIP(MIT) 가중치만 사용 — 상용 RawBlow에 번들·재배포 가능.

ONNX는 224×224 RGB 배치를 L2 정규화한 이미지 임베딩으로 변환한다.
동반 JSON에는 Good/Bad 프롬프트와 네 의미 축의 텍스트 임베딩을 저장한다.

사용: python scripts/export_clip_embed.py --backbone ViT-B-32 --out dist/models [--verify <img_dir>]
"""
import argparse
import json
from pathlib import Path

from export_clip_axes import PAIRS, sha256

BACKBONES = {
    "RN50": ("clip_rn50", 1024),
    "ViT-B-32": ("clip_vit_b32", 512),
    "ViT-L-14": ("clip_vit_l14", 768),
}
MEAN = (0.48145466, 0.4578275, 0.40821073)
STD = (0.26862954, 0.2613026, 0.2757771)


def build(backbone):
    import open_clip
    import torch
    import torch.nn as nn

    model, _, _ = open_clip.create_model_and_transforms(backbone, pretrained="openai")
    model.eval()
    prompts = ["Good photo.", "Bad photo."]
    for _, positive, negative in PAIRS:
        prompts.extend([positive, negative])
    tokenizer = open_clip.get_tokenizer(backbone)
    with torch.no_grad():
        text = model.encode_text(tokenizer(prompts))
        text = text / text.norm(dim=-1, keepdim=True)
        scale = model.logit_scale.exp().item()

    backbone_id, dim = BACKBONES[backbone]
    if tuple(text.shape) != (len(prompts), dim):
        raise ValueError(f"unexpected {backbone} text embeddings shape {text.shape}")
    vectors = text.tolist()
    prior = {
        "format_version": 1,
        "backbone": backbone_id,
        "dim": dim,
        "logit_scale": scale,
        "good_prompt": prompts[0],
        "bad_prompt": prompts[1],
        "good_text_emb": vectors[0],
        "bad_text_emb": vectors[1],
        "axes": [
            {
                "name": name,
                "positive_prompt": positive,
                "negative_prompt": negative,
                "positive_emb": vectors[2 + 2 * i],
                "negative_emb": vectors[3 + 2 * i],
            }
            for i, (name, positive, negative) in enumerate(PAIRS)
        ],
    }

    class ClipEmbed(nn.Module):
        def __init__(self, visual):
            super().__init__()
            self.visual = visual

        def forward(self, image):
            f = self.visual(image)
            return f / f.norm(dim=-1, keepdim=True)

    return ClipEmbed(model.visual).eval(), prior


def verify(model_path, prior_path, img_dir):
    import numpy as np
    import onnxruntime as ort
    from PIL import Image

    prior = json.loads(prior_path.read_text(encoding="utf-8"))
    axes = {axis["name"]: axis for axis in prior["axes"]}
    pairs = [(prior["good_text_emb"], prior["bad_text_emb"])]
    for name in ("genre_portrait", "sharp"):
        pairs.append((axes[name]["positive_emb"], axes[name]["negative_emb"]))
    # softmax([a,b])[0] equals sigmoid(a-b).
    directions = np.array([np.subtract(pos, neg) for pos, neg in pairs]) * prior["logit_scale"]
    mean, std = np.asarray(MEAN, np.float32), np.asarray(STD, np.float32)
    paths = sorted(p for p in img_dir.iterdir()
                   if p.is_file() and p.suffix.lower() in {".jpg", ".jpeg", ".png", ".webp", ".tif", ".tiff"})
    if not paths:
        raise ValueError(f"no verification images in {img_dir}")
    session = ort.InferenceSession(str(model_path), providers=["CPUExecutionProvider"])
    print(f"\nverify with {model_path} and {prior_path}")
    print("image\tnorm\tP(good)\tgenre_portrait\tsharp")
    for path in paths:
        with Image.open(path) as img:
            rgb = img.convert("RGB").resize((224, 224), Image.Resampling.BICUBIC)
            x = (np.asarray(rgb, np.float32) / 255.0 - mean) / std
        output, = session.run(["embedding"], {"image": x.transpose(2, 0, 1)[None]})
        if output.shape != (1, prior["dim"]):
            raise ValueError(f"{path}: unexpected embedding shape {output.shape}")
        f = output[0]
        norm = np.linalg.norm(f)
        if not np.isclose(norm, 1.0, atol=1e-3, rtol=0):
            raise ValueError(f"{path}: expected unit embedding, got norm {norm}")
        logits = directions @ (f / norm)
        scores = np.exp(-np.logaddexp(0.0, -logits))
        print(f"{path.name}\t{norm:.5f}\t" + "\t".join(f"{s:.4f}" for s in scores))


def report(label, path):
    print(f"[{label}] {path}  {path.stat().st_size:,} bytes  sha256={sha256(path)}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--backbone", choices=list(BACKBONES), default="ViT-B-32")
    ap.add_argument("--out", type=Path, default=Path("dist/models"))
    ap.add_argument("--no-quant", action="store_true", help="int8 양자화 생략")
    ap.add_argument("--verify", type=Path, help="이미지 폴더로 ONNX와 프라이어 검증")
    args = ap.parse_args()

    import torch

    args.out.mkdir(parents=True, exist_ok=True)
    wrapper, prior = build(args.backbone)
    stem = f"clip-embed-{args.backbone}"
    fp32 = args.out / f"{stem}.onnx"
    # The legacy ONNX exporter needs the decomposed attention operators for ViT.
    torch.backends.mha.set_fastpath_enabled(False)
    torch.onnx.export(
        wrapper, torch.zeros(1, 3, 224, 224), str(fp32),
        input_names=["image"], output_names=["embedding"],
        opset_version=17, dynamic_axes={"image": {0: "batch"}, "embedding": {0: "batch"}},
        dynamo=False,
    )
    report("fp32", fp32)
    out_model = fp32
    if not args.no_quant:
        from onnxruntime.quantization import QuantType, quantize_dynamic

        int8 = args.out / f"{stem}.int8.onnx"
        # Keep convolution on the float kernel. CPU EP supports dynamic QInt8 MatMul.
        quantize_dynamic(str(fp32), str(int8), weight_type=QuantType.QInt8,
                         op_types_to_quantize=["MatMul", "Gemm"])
        report("int8", int8)
        out_model = int8

    coldstart = args.out / f"{stem}.coldstart.json"
    coldstart.write_text(json.dumps(prior, allow_nan=False) + "\n", encoding="utf-8")
    report("coldstart", coldstart)

    if args.verify:
        verify(out_model, coldstart, args.verify)


if __name__ == "__main__":
    main()
