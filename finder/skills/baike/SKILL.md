---
name: baike
display_name: 百度百科
asset_kinds:
  - avatar
api_hosts:
  - baike.baidu.com
download_hosts:
  - bkimg.cdn.bcebos.com
  - "*.bcebos.com"
rate_limit_rpm: 30
priority: 20
default_enabled: true
region: domestic
user_agent: browser
---

# 百度百科 (Baidu Baike) Domestic General Avatar Source

Primary domestic keyless avatar source for real people (singers, actors, voice actors, streamers), film/TV roles, historical figures, and general Chinese subjects; also a fast fallback when `moegirl` has no portrait for an ACGN character.

## Lemma Card API Endpoint

- Method: `GET`
- URL:
  `https://baike.baidu.com/api/openapi/BaikeLemmaCardApi?scope=103&format=json&appid=379020&bk_key=<URL_encoded_中文词条>&bk_length=200`
- **Browser User-Agent (Automatic)**: The host automatically attaches a standard desktop browser `User-Agent` for `baike.baidu.com` and `*.bcebos.com` (default bot UA returns `{"errno":2}`). Do not supply custom spoofed headers manually.

## Reading Results

- Verify that the response JSON is a non-empty object without an error (`errno`).
- Inspect:
  - `title` and `abstract`: confirm the lemma matches the exact target person or character (guard against homonym disambiguation).
  - `image`: portrait image URL on `bkimg.cdn.bcebos.com` (for example `https://bkimg.cdn.bcebos.com/pic/...`).
  - `url` (or `wapUrl`): attribution reference page.

## Extensionless Image URL Note

- Baidu Baike image URLs on `bkimg.cdn.bcebos.com` normally have **NO file extension** (no `.jpg`/`.png` suffix in the URL path), yet serve valid JPEG/PNG/WebP bytes (`Content-Type: image/jpeg` etc.).
- The workspace validates avatars via `Content-Type` and file magic bytes rather than URL suffix, so you can pass the `image` URL directly as `avatar_url` or to `ws_fetch` (`<= 2 MiB`; still reject `.svg`).

## Fallback Rules

- If the API returns `{}` or no `image`, retry once with a cleaner canonical Chinese name (strip suffixes like `"音色"`, `"声音"`, or `"RVC"`).
- If still empty or unrelated, switch to `anilist` (for ACGN characters) or leave the avatar empty cleanly.
