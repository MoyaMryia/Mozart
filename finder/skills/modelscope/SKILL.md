---
name: modelscope
display_name: ModelScope
asset_kinds:
  - rvc
api_hosts:
  - www.modelscope.cn
  - modelscope.cn
download_hosts:
  - www.modelscope.cn
  - modelscope.cn
  - "*.modelscope.cn"
  - "*.aliyuncs.com"
token_slot: modelscope_token
rate_limit_rpm: 30
priority: 10
default_enabled: true
region: domestic
---

# ModelScope RVC Weight Source

Primary domestic RVC voice weight source (low latency; strong coverage of Chinese, anime, game, and community RVC models). Query this source FIRST before falling back to other weight sources.

## Search Endpoint

- Send `PUT` with a JSON object in `json_body` (ALWAYS pass `json_body`; NEVER use `PageSize > 6` because `PageSize: 10` approaches the 64 KB response limit and truncates candidates):
  - Method: `PUT`
  - URL: `https://www.modelscope.cn/api/v1/dolphin/models`
  - Headers: `{"Content-Type": "application/json"}`
  - `json_body`:
    ```json
    {"PageSize": 6, "PageNumber": 1, "SortBy": "Default", "Target": "", "SingleCriterion": [], "Name": "<keyword>"}
    ```
- Read candidates from `Data.Model.Models[]`:
  - Namespace: `Path`
  - Repository name: `Name`
  - Localized title: `ChineseName`
  - License: `License`
  - Description: `Description`

## Multi-Alias Query Playbook

- Start with concise Chinese or English queries combining the target name with `rvc`, for example `<中文名> rvc`, `<中文名> 语音`, or `<中文名>`.
- Many ModelScope RVC uploads are multi-character collection repositories named after a game or anime series. If a character query returns empty, search `<作品名> rvc` or `<英文/罗马音姓氏> rvc`, then inspect the collection directory tree.
- Advance `PageNumber` (`2`, `3`) only when page 1 already contains relevant RVC repositories; otherwise switch aliases or move to `huggingface` (`hf-mirror.com`).

## Listing Repository Files (Avoid 64 KB Overflow)

- Always list the repository root non-recursively FIRST:
  `GET https://www.modelscope.cn/api/v1/models/{ns}/{name}/repo/files?Revision=master&Recursive=False`
- Drill into a matching subdirectory (`Type == "tree"`) using `Root={encoded_subdir}`:
  `GET https://www.modelscope.cn/api/v1/models/{ns}/{name}/repo/files?Revision=master&Recursive=False&Root={encoded_subdir}`
- Only set `Recursive=True` on small single-voice repos; large collection repos exceed 64 KB when listed recursively.
- If `Revision=master` returns empty or `404`, retry once with `Revision=main`.
- Inspect `Data.Files[]` (`Path`, `Name`, `Size`, `Type`) to find `.pth`, `.index`, `.zip`, and bundled raster preview images.

## Download URL Construction

- Preferred direct resolve template (URL-encode spaces and non-ASCII segments in `{path}`):
  `https://www.modelscope.cn/models/{ns}/{name}/resolve/master/{encoded_path}`
- Alternative API download template (URL-encode the full `{path}`):
  `https://www.modelscope.cn/api/v1/models/{ns}/{name}/repo?Revision=master&FilePath={encoded_path}`
- Replace `master` with `main` if the repository uses `main`.
- Redirects (`302`) resolve to `*.modelscope.cn` or `*.aliyuncs.com`.

## Selection Warnings and Guidelines

- **Skip oversized files**: always inspect `Size` first; skip any single file above `512 MiB`, and skip uncompressed `.index` files exceeding `512 MiB` (or vastly larger than the `.pth`).
- Prefer higher-epoch RVC v2 checkpoints (`f0` + RMVPE, `40k`/`48k`, e.g. `e200` / `e300` over `e10`) paired with a compact `.index` (`added_IVF*.index` or `trained_*.index`), or a clean self-contained `.zip`.
- Check the repository or target subdirectory for a bundled raster preview image (`.png`, `.jpg`, `.jpeg`, `.webp`; never `.svg`) before querying external avatar sources.
- Always surface the model page URL (`https://www.modelscope.cn/models/{ns}/{name}`), author namespace (`Path`), and declared license.
