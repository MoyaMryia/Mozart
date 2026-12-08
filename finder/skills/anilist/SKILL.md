---
name: anilist
display_name: AniList
asset_kinds:
  - avatar
api_hosts:
  - graphql.anilist.co
download_hosts:
  - s4.anilist.co
  - "*.anilist.co"
rate_limit_rpm: 30
priority: 30
default_enabled: true
region: global
---

# AniList Public ACGN Avatar Source

Reliable keyless anime/manga/game character avatar source using English or Japanese romaji names. Use as the ACGN fallback when repository previews and domestic sources (`moegirl`, `baike`) do not yield a suitable portrait, or directly when the target name is in English/romaji.

## GraphQL Character Image Query

- Method: `POST`
- URL: `https://graphql.anilist.co`
- Headers: `{"Content-Type": "application/json"}`
- `json_body` (pass as a JSON object; ALWAYS search with **English or romaji** name because Chinese titles rarely match on AniList):
  ```json
  {
    "query": "query ($search: String) { Page(perPage: 5) { characters(search: $search) { id name { full native } image { medium large } siteUrl } } }",
    "variables": {"search": "<english_or_romaji_name>"}
  }
  ```

## Reading Results and Selection

- Inspect `data.Page.characters[]`:
  - Cross-check `name.full` and `name.native` (kanji/kana) to confirm exact character identity.
  - Prefer `image.large` (sharp portrait) or `image.medium` on `s4.anilist.co` (`.png`, `.jpg`, `.jpeg`, or `.webp`, `<= 2 MiB`; skip `default.jpg` placeholders and `.svg`).
  - Record `siteUrl` for attribution.
- If `"First Last"` returns no match, retry once with `"Last First"` or the distinctive surname/given name alone.

## Fetching and Curating

- Pass the selected `s4.anilist.co` URL as `avatar_url` on candidate cards, or download via `ws_fetch` into the staging workspace and pass the local relative path to `ws_curate`.
- If no confident match exists, omit the avatar cleanly.
