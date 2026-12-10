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

# AniList Public ACGN Profile & Avatar Source

Reliable keyless anime, manga, and game character profile and avatar source using English or Japanese romaji names. Use to confirm exact foreign/native names, aliases, source work titles, gender, persona notes, and portraits (or as an ACGN avatar fallback when domestic sources do not yield a portrait).

## GraphQL Character Profile & Image Query

- Method: `POST`
- URL: `https://graphql.anilist.co`
- Headers: `{"Content-Type": "application/json"}`
- `json_body` (pass as a JSON object; ALWAYS search with **English or romaji** name because Chinese titles rarely match on AniList):
  ```json
  {
    "query": "query ($search: String) { Page(perPage: 3) { characters(search: $search) { id name { full native alternative } gender age description(asHtml: false) image { medium large } siteUrl media(perPage: 3, sort: POPULARITY_DESC) { nodes { title { romaji native english } type } } } } }",
    "variables": {"search": "<english_or_romaji_name>"}
  }
  ```

## Reading Results and Selection

- Inspect `data.Page.characters[]`:
  - `name.full`, `name.native`, `name.alternative`: English/romaji full name, Japanese kanji/kana, and aliases to expand weight search keywords.
  - `gender`, `age`, `description`: persona and vocal hints for `voice_hint`, `note`, and `sculptor_params`.
  - `media.nodes[].title`: source work titles (`romaji`, `native`, `english`) for locating collection repositories.
  - `image.large` / `image.medium`: sharp portrait on `s4.anilist.co` (`.png`, `.jpg`, `.jpeg`, or `.webp`, `<= 2 MiB`; skip `default.jpg` placeholders and `.svg`).
  - `siteUrl`: attribution reference page.
- If `"First Last"` returns no match, retry once with `"Last First"` or the distinctive surname/given name alone.

## Fetching and Curating

- Pass the selected `s4.anilist.co` URL as `avatar_url` on candidate cards (if already retrieved), or download via `ws_fetch` into the staging workspace and pass the local relative path to `ws_curate`.
- If no confident match exists, omit the avatar cleanly.
