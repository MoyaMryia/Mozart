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

# 萌娘百科 (Moegirlpedia) Domestic ACGN Profile & Avatar Source

Primary domestic keyless source for anime, manga, game, Vocaloid, and VTuber character profiles (work title, personality traits) and square portrait avatars.

## Exact 2-Step MediaWiki Workflow

### Step 1 — Resolve Exact Chinese Page Title (`action=opensearch`)

- **CRITICAL**: `action=query&list=search` and `prop=revisions` are DISABLED on Moegirl (`action-notallowed`). ALWAYS use `action=opensearch` to discover page titles, and NEVER request `prop=revisions`.
- Request:
  `GET https://zh.moegirl.org.cn/api.php?action=opensearch&search=<URL_encoded_中文名>&limit=5&format=json`
- Response is a 4-element JSON array: `[query, titles[], descriptions[], urls[]]`.
- Pick the exact character page title from `titles[]` (index `1`).
- If you already know the canonical Chinese character title, you may call Step 2 directly (it follows redirects automatically) and fall back to Step 1 if the page is missing.

### Step 2 — Fetch Portrait Thumbnail, Intro & Trait Categories

- Request:
  `GET https://zh.moegirl.org.cn/api.php?action=query&titles=<URL_encoded_title>&redirects=1&prop=pageimages|extracts|categories&pithumbsize=512&exintro=1&explaintext=1&exchars=400&cllimit=15&format=json`
- Inspect `query.pages.<pageid>`:
  - `title`: resolved canonical Chinese title.
  - `extract`: short plain-text intro identifying the source work and character role.
  - `categories[]`: work title and character trait tags (e.g., `Category:<作品名>`, personality traits) useful for `tags`, `voice_hint`, and `sculptor_params`.
  - `thumbnail.source`: ~480–512 px square/portrait thumbnail hosted on `storage.moegirl.org.cn`, `img.moegirl.org.cn`, or `commons.moegirl.org.cn`.
  - Reference page URL: `https://zh.moegirl.org.cn/{encoded_title}`.

## Selection and Fallback Rules

- Prefer `thumbnail.source` raster images (`.png`, `.jpg`, `.jpeg`, or `.webp`, `<= 2 MiB`) as ACGN avatars.
- **Strictly skip `.svg`** files and site/icon graphics.
- Moegirl `extract` does not always list foreign or romaji names; pair with `baike` (Chinese structured `card[]`) or `anilist` (English/romaji) when you need foreign aliases or voice actors.
- If a page has no `thumbnail` field or returns no confident character match, immediately fall back to `baike` or `anilist` rather than retrying Moegirl.
- Pass the allowlisted thumbnail URL as `avatar_url` when presenting a remote candidate card (if already known), or download via `ws_fetch` during workspace curation and pass the local path to `ws_curate`.
