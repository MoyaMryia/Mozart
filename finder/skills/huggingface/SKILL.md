---
name: huggingface
display_name: Hugging Face
asset_kinds:
  - rvc
api_hosts:
  - huggingface.co
  - hf-mirror.com
download_hosts:
  - huggingface.co
  - hf-mirror.com
  - "*.hf.co"
  - "*.huggingface.co"
token_slot: hf_token
rate_limit_rpm: 60
---

# Hugging Face RVC Weight Source

## Search Endpoints

- Primary host: `huggingface.co`
- Fallback mirror: `hf-mirror.com` (switch automatically if primary times out, resets, or returns 5xx)
- Search repositories:
  `GET https://{host}/api/models?search=<query>+rvc&limit=10`
- Useful query fields: `id` (`<owner>/<repo>`), `tags`, `downloads`, `likes`, `lastModified`, `gated`. Skip gated or private repositories that return `401`/`403` unless the user has configured an optional token.

## Inspecting Repository Files and Collections

- List root tree:
  `GET https://{host}/api/models/{owner}/{repo}/tree/main`
- Drill into nested collection folders (URL-encode spaces and non-ASCII segments):
  `GET https://{host}/api/models/{owner}/{repo}/tree/main/{subdir}`
- Read model card for architecture, sample rate, pitch method, and license:
  `GET https://{host}/{owner}/{repo}/raw/main/README.md`
- File size reading:
  - Regular files report byte length in `size`.
  - Git LFS pointers store the real weight byte length in `lfs.size`; always use `lfs.size` when present to verify quota fit before downloading.

## Download URL Construction

- Resolve URL template:
  `https://{host}/{owner}/{repo}/resolve/main/{encoded_file_path}`
- Downloads redirect (`302`) to CDN hosts under `*.hf.co` or `*.huggingface.co`, which are permitted by `download_hosts`.

## Selection Guidelines

- Prefer RVC v2 checkpoints trained with pitch guidance (`f0`) and RMVPE compatibility (`40k` or `48k` sample rate).
- Prefer a clean `.pth` paired with a compact `.index`, or a self-contained `.zip` archive under the single-file upload limit (`512 MiB`).
- When a collection repository contains multiple speakers in subdirectories, drill down until the target speaker's `.pth` / `.zip` is located instead of downloading an entire multi-gigabyte archive.
- Check the same folder or repository root for a preview image (`.png`, `.jpg`, `.jpeg`, `.webp`; never `.svg`) before searching external avatar sources.
- Always surface the repository page URL (`https://huggingface.co/{owner}/{repo}`), author/namespace, and license from the model card.
