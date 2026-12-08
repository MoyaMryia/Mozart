---
name: moegirl
display_name: 萌娘百科
asset_kinds:
  - avatar
api_hosts:
  - zh.moegirl.org.cn
download_hosts:
  - storage.moegirl.org.cn
  - img.moegirl.org.cn
  - commons.moegirl.org.cn
rate_limit_rpm: 30
priority: 10
default_enabled: true
region: domestic
---

# 萌娘百科 (Moegirlpedia) Domestic ACGN Avatar Source

Primary domestic keyless avatar source for anime, manga, game, Vocaloid, and VTuber characters. Use when the weight repository or archive does not already include a suitable raster preview image.

## Exact 2-Step MediaWiki Workflow

### Step 1 — Resolve Exact Chinese Page Title (`action=opensearch`)

- **CRITICAL**: `action=query&list=search` is DISABLED on Moegirl (`action-notallowed`). ALWAYS use `action=opensearch` to discover page titles!
- Request:
  `GET https://zh.moegirl.org.cn/api.php?action=opensearch&search=<URL_encoded_中文名>&limit=5&format=json`
- Response is a 4-element JSON array: `[query, titles[], descriptions[], urls[]]`.
- Pick the exact character page title from `titles[]` (index `1`).
- If you already know the canonical Chinese character title, you may call Step 2 directly and fall back to Step 1 if the page is missing.

### Step 2 — Fetch Portrait Thumbnail (`action=query&prop=pageimages`)

- Request:
  `GET https://zh.moegirl.org.cn/api.php?action=query&titles=<URL_encoded_title>&redirects=1&prop=pageimages&format=json&pithumbsize=512`
- Inspect `query.pages.<pageid>.thumbnail.source`:
  - Returns a 512 px portrait thumbnail hosted on `storage.moegirl.org.cn`, `img.moegirl.org.cn`, or `commons.moegirl.org.cn`.
  - Reference page URL: `https://zh.moegirl.org.cn/{encoded_title}`.

## Selection and Fallback Rules

- Prefer the `thumbnail.source` raster image (`.png`, `.jpg`, `.jpeg`, or `.webp`, `<= 2 MiB`).
- **Strictly skip `.svg`** files and site/icon graphics.
- If a page has no `thumbnail` field or returns no confident character match, immediately fall back to `baike` (for Chinese entries) or `anilist` (using English/romaji name) rather than retrying Moegirl.
- Pass the allowlisted thumbnail URL directly as `avatar_url` when presenting a remote candidate card, or download via `ws_fetch` during workspace curation and pass the local path to `ws_curate`.
