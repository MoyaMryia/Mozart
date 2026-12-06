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
---

# ModelScope RVC Weight Source

## Search Endpoint

- Search models using `PUT` with a JSON request body:
  - Method: `PUT`
  - URL: `https://www.modelscope.cn/api/v1/dolphin/models`
  - Headers: `{"Content-Type": "application/json"}`
  - JSON body:
    ```json
    {"PageSize": 10, "PageNumber": 1, "Name": "<query>"}
    ```
- Read candidates from `Data.Model.Models[]`:
  - Namespace: `Path`
  - Repository name: `Name`
  - Localized title: `ChineseName`
  - License: `License`
  - Description: `Description`

## Listing Repository Files

- List files recursively:
  `GET https://www.modelscope.cn/api/v1/models/{ns}/{name}/repo/files?Revision=master&Recursive=True`
- If `Revision=master` returns empty or `404`, retry with `Revision=main`.
- Inspect `Data.Files[]` entries (`Path`, `Size`, `Type`) to locate `.pth`, `.index`, `.zip`, and optional raster preview images.

## Download URL Construction

- Direct file download template (URL-encode `{path}`):
  `https://www.modelscope.cn/api/v1/models/{ns}/{name}/repo?Revision=master&FilePath={path}`
- Redirects (`302`) resolve to CDN hosts under `*.modelscope.cn` or `*.aliyuncs.com`.

## Selection Warnings and Guidelines

- **Skip oversized uncompressed `.index` files**: some repositories ship raw feature index files exceeding `512 MiB`. Always check `Size` first and skip any `.index` above `512 MiB` (or far larger than the `.pth`).
- Prefer a higher-epoch `.pth` (for example `e200` / `e300` over early checkpoints like `e10`) paired with a compact/compressed `.index` (such as `added_IVF*.index` or `trained_*.index`).
- Prefer RVC v2 checkpoints with `f0` and RMVPE support; verify compatibility with `ws_inspect` after fetching.
- Check the repository file tree for a bundled preview image (`.png`, `.jpg`, `.jpeg`, `.webp`; skip `.svg`) before querying external avatar sources.
- Always surface the model page URL (`https://www.modelscope.cn/models/{ns}/{name}`), author namespace, and declared license.
