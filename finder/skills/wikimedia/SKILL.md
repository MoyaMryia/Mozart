---
name: wikimedia
display_name: Wikimedia / Wikipedia
asset_kinds:
  - avatar
api_hosts:
  - zh.wikipedia.org
  - en.wikipedia.org
  - commons.wikimedia.org
download_hosts:
  - upload.wikimedia.org
rate_limit_rpm: 30
priority: 90
default_enabled: false
region: global
---

# Wikimedia / Wikipedia Public Profile & Avatar Source (Optional / Global Network)

Optional global encyclopedia profile and openly licensed raster portrait source (disabled by default; enable in settings when global network or proxy access to Wikipedia/Wikimedia is available).

## Wikipedia Summary & `pageimages` Lookup

- **Fast summary** (when exact page title is known):
  - `GET https://zh.wikipedia.org/api/rest_v1/page/summary/{encoded_title}`
  - `GET https://en.wikipedia.org/api/rest_v1/page/summary/{encoded_title}`
  - Read `title`, `description` (one-line identity), `extract` (concise biography/summary), `thumbnail.source` (raster `.png`, `.jpg`, `.jpeg`, `.webp`; skip `.svg`), and `content_urls.desktop.page`.
- **Single-call search + `pageimages`** (when exact title is unknown):
  - `GET https://en.wikipedia.org/w/api.php?action=query&generator=search&gsrsearch=<query>&gsrlimit=5&prop=pageimages|extracts&exintro=1&explaintext=1&exchars=300&pithumbsize=512&format=json`
  - (Use `zh.wikipedia.org` for Chinese titles.)
  - Read `query.pages.*.extract` and `query.pages.*.thumbnail.source` on `upload.wikimedia.org`.

## Wikimedia Commons `imageinfo` Search (Open Licenses)

- Query Commons file namespace with 512 px raster thumbnail and license metadata:
  `GET https://commons.wikimedia.org/w/api.php?action=query&generator=search&gsrnamespace=6&gsrsearch=<query>&gsrlimit=5&prop=imageinfo&iiprop=url|mime|size|extmetadata&iiurlwidth=512&format=json`
- Inspect `query.pages.*.imageinfo[0]`:
  - Prefer `thumburl` (raster thumbnail on `upload.wikimedia.org`) or `url` if already `.png`/`.jpg`/`.webp` and `<= 2 MiB`.
  - **Strictly skip** `mime == "image/svg+xml"` or `.svg` URLs.
  - Record license from `extmetadata.LicenseShortName.value` for attribution.

## Fallback Rules

- If `SourceUnavailable` is returned, stop calling Wikipedia/Wikimedia immediately and switch to `baike`, `moegirl`, or `anilist`.
- Download via `ws_fetch` and pass the relative path to `ws_curate`; omit avatar cleanly if no accurate raster portrait exists.
