---
name: huggingface
display_name: Hugging Face
asset_kinds:
  - rvc
api_hosts:
  - hf-mirror.com
  - huggingface.co
download_hosts:
  - hf-mirror.com
  - "*.hf-mirror.com"
  - huggingface.co
  - "*.huggingface.co"
  - cdn-lfs.huggingface.co
  - cdn-lfs-us-1.huggingface.co
  - cdn-lfs.hf.co
  - cas-bridge.xethub.hf.co
  - "*.hf.co"
token_slot: hf_token
rate_limit_rpm: 60
priority: 20
default_enabled: true
region: domestic
---

# Hugging Face RVC Weight Source (Mirror-First)

Large global catalog of RVC voice checkpoints, accessed mirror-first via `hf-mirror.com` for fast, reliable domestic connectivity.

## Host Priority

- **Primary host**: `https://hf-mirror.com` — ALWAYS use `hf-mirror.com` first for API searches, tree inspection, README reads, and download URLs.
- **Global fallback**: `https://huggingface.co` — only try if `hf-mirror.com` returns an error or `SourceUnavailable`. If `huggingface.co` returns `SourceUnavailable`, do NOT retry it; stay on `hf-mirror.com` or switch to `modelscope`/`github`.

## Search Endpoint & Short-Token Strategy

- Endpoint:
  `GET https://hf-mirror.com/api/models?search=<short_tokens>&limit=10`
- **CRITICAL — Token AND-Matching Rule**:
  - Hugging Face `?search=` requires EVERY space-separated token to match the repository identifier.
  - Queries with 3–4 words (for example `<given>+<family>+rvc`) frequently return `[]` even when matching repositories exist!
  - ALWAYS keep queries to **1–2 short tokens**: e.g. `<surname>+rvc`, `<given_name>+rvc`, `<series>+rvc`, or `<character_romaji>` alone (without `rvc`), then confirm RVC weights via the file tree.
  - Issue parallel short queries across surname, given name, Chinese name, or series name when searching anime/game voices.
- Read fields: `id` (`<owner>/<repo>`), `tags`, `downloads`, `likes`, `lastModified`, `gated`. Skip gated/private repos returning `401`/`403` unless an optional token is configured.

## Inspecting Repository Tree and Model Card

- List repository root:
  `GET https://hf-mirror.com/api/models/{owner}/{repo}/tree/main`
- Drill into nested collection folders (URL-encode spaces and non-ASCII path segments):
  `GET https://hf-mirror.com/api/models/{owner}/{repo}/tree/main/{encoded_subdir}`
- Read model card for architecture, sample rate, pitch method, and license:
  `GET https://hf-mirror.com/{owner}/{repo}/raw/main/README.md`
- **Reading real file sizes**:
  - Git LFS pointers store the true weight byte length in `lfs.size` (`size` is only the tiny pointer file). Always read `lfs.size` when present; fall back to `size` for regular files.

## Download URL Construction

- Direct resolve URL (prefer `hf-mirror.com` so downloads stay fast):
  `https://hf-mirror.com/{owner}/{repo}/resolve/main/{encoded_file_path}`
- Downloads redirect (`302`) to `*.hf-mirror.com`, `cas-bridge.xethub.hf.co`, `cdn-lfs*.hf.co`, `*.hf.co`, or `*.huggingface.co` — all allowlisted in `download_hosts`.

## Selection Guidelines

- Prefer RVC v2 checkpoints with pitch guidance (`f0`) and RMVPE support (`40k` or `48k` sample rate).
- Prefer a clean `.pth` paired with a compact `.index`, or a self-contained `.zip` under `512 MiB`.
- In multi-speaker collection repositories, drill down to the target speaker's `.pth` / `.zip` instead of downloading a multi-gigabyte archive.
- Check the same folder or repository root for a raster preview image (`.png`, `.jpg`, `.jpeg`, `.webp`; never `.svg`) before querying external avatar sources.
- Always surface the repository page URL (`https://huggingface.co/{owner}/{repo}`), author/namespace, and declared license.
