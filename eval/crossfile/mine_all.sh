#!/bin/bash
# Rebuild candidates.jsonl exactly as mined on 2026-12-20: --head pins the
# newest commit considered on each default branch and mine_fixes.py's --since
# default (2026-01-01) the oldest. No GitHub API calls; clones go to
# ~/.cache/quorum-eval-real. The order is the index screened.tsv keys on.
# Also mined, with no candidates: biomejs/biome, gravitational/teleport,
# home-assistant/core, immich-app/immich, n8n-io/n8n, pola-rs/polars,
# pydantic/pydantic-ai, vitejs/vite, withastro/astro (their squash messages
# do not name the PR that introduced a defect in the form the miner matches).
set -euo pipefail
cd "$(dirname "$0")"
T=$(mktemp -d)
while read -r repo head; do
  python3 mine_fixes.py "$repo" --head "$head" >> "$T/candidates.jsonl"
done <<'HEADS'
BerriAI/litellm 1ff4875f6f198a5d1014570619a3291d5f02702c
apache/airflow e0f3eaf193cc784d1cef1dc33eb323bbc43e1572
astral-sh/ruff 01397a117be1973821743ecb44715606de277111
astral-sh/uv ddcca5d28fd71fe7c9a8848c5e1acbc192604e6b
denoland/deno e619bfc68843e4f0b4333622a979e2e9d47ae4b8
go-gitea/gitea b32c60f139786dfe50d498f78ea94719f5ede9e1
grafana/grafana 245bff35ca89776c537c1ed55b659210c4298789
mastra-ai/mastra 6fd9a5fc6f15aa93dbcc85f082c803da99fca13f
ollama/ollama 8a71c43b48a2f3adc89651b62d0ee95060f08cea
openai/codex ad29dc197acc3e38c27f01969b6826214825e188
tailscale/tailscale 6f3a7a0da92249fbf42880a18bb4649567fda9cb
twentyhq/twenty b3b1d065f6a470342c35c8a401da04d31028ddaa
zed-industries/zed ea378e1a69fad0984c8507b5dfa1f3e126348d6c
HEADS
mv "$T/candidates.jsonl" candidates.jsonl
python3 make_cases.py
