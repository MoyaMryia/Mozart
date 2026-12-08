---
name: bangumi
display_name: Bangumi
asset_kinds:
  - avatar
api_hosts:
  - api.bgm.tv
download_hosts:
  - lain.bgm.tv
  - "*.bgm.tv"
rate_limit_rpm: 30
priority: 80
default_enabled: false
region: global
---

# Bangumi Public Profile & Avatar Source (Optional / Global Network)

Optional ACGN character profile and avatar source (disabled by default; enable in settings when global network or proxy access to `api.bgm.tv` / `lain.bgm.tv` is available).

## Search Endpoints

- **Character search** (preferred):
  - Method: `POST`
  - URL: `https://api.bgm.tv/v0/search/characters`
  - Headers: `{"Content-Type": "application/json"}` (the host sends `User-Agent: mozart-finder/0.1` automatically)
  - `json_body`:
    ```json
    {"keyword": "<character_name>"}
    ```
- **Subject search** (fallback for anime/game cover art when no character entry exists):
  - Method: `POST`
  - URL: `https://api.bgm.tv/v0/search/subjects`
  - Headers: `{"Content-Type": "application/json"}`
  - `json_body`:
    ```json
    {"keyword": "<work_title>"}
    ```

## Reading Results and Selection

- Inspect `data[]`:
  - `id`: numeric entry ID (reference page: `https://bgm.tv/character/{id}` or `https://bgm.tv/subject/{id}`)
  - `name`, `gender`, and `summary`: original name, gender, and persona summary for identity confirmation and vocal hints
  - `infobox[]`: structured fields such as `简体中文名`, `别名` (`英文名`/`昵称`), and `性别` for expanding search keywords and filling metadata
  - `images.grid`: preferred square face-cropped avatar URL on `lain.bgm.tv` (always prefer `images.grid` over tall full-body portraits)
  - `images.small` / `images.medium`: fallback URL on `lain.bgm.tv` only when `images.grid` is missing
- Accept only raster `.jpg`, `.png`, or `.webp` (`<= 2 MiB`; never `.svg`).

## Fallback Rules

- If `SourceUnavailable` is returned, stop calling Bangumi immediately and switch to `moegirl`, `baike`, or `anilist`.
- Download the chosen image via `ws_fetch` into the staging workspace and pass the local path to `ws_curate`; leave the avatar empty if no confident match exists.
