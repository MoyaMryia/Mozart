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

# 百度百科 (Baidu Baike) Domestic Character Profile & Avatar Source

Primary domestic keyless source for character and person profile lookup (Chinese name, foreign/romaji name, aliases, gender, voice actors, source work, biography) and portrait avatars. Works well for real people (singers, actors, voice actors, streamers), film/TV roles, and popular Chinese ACGN or game characters.

## Lemma Card API Endpoint

- Method: `GET`
- URL:
  `https://baike.baidu.com/api/openapi/BaikeLemmaCardApi?scope=103&format=json&appid=379020&bk_key=<URL_encoded_中文词条>&bk_length=300`
- **Browser User-Agent (Automatic)**: The host automatically attaches a standard desktop browser `User-Agent` for `baike.baidu.com` and `*.bcebos.com` (default bot UA returns `{"errno":2}`). Do not supply custom spoofed headers manually.

## Reading Profile Fields and Portrait

- Verify that the response JSON is a non-empty object without an error (`errno`).
- Inspect top-level summary fields:
  - `title` and `desc`: canonical Chinese entry title and one-line identity (profession or source work). Confirm exact identity to guard against homonyms.
  - `abstract`: concise biography and persona summary for judging vocal traits (`voice_hint`, `note`, `sculptor_params`).
- Inspect `card[]` structured infobox entries (`name`, `value[]`; strip inline HTML tags such as `<a>` or `<sup>`):
  - `外文名`: official English, Japanese, or romaji names for Hugging Face and GitHub searches.
  - `别名` / `昵称`: common nicknames and alternate titles for multi-alias searches.
  - `性别`, `配音`, `登场作品`, `年龄`: gender, voice actors (CV), source work (for collection-repo searches), and age cues.
- Inspect portrait and reference link:
  - `image`: portrait image URL on `bkimg.cdn.bcebos.com` (for example `https://bkimg.cdn.bcebos.com/pic/...`).
  - `url` (or `wapUrl`): attribution reference page. Baike often returns `http://`; convert to `https://` or omit when HTTPS links are required.

## Extensionless Image URL Note

- Baidu Baike image URLs on `bkimg.cdn.bcebos.com` normally have **NO file extension** (no `.jpg`/`.png` suffix in the URL path), yet serve valid JPEG/PNG/WebP bytes (`Content-Type: image/jpeg` etc.).
- The workspace validates avatars via `Content-Type` and file magic bytes rather than URL suffix, so you can pass the `image` URL directly as `avatar_url` or to `ws_fetch` (`<= 2 MiB`; still reject `.svg`).

## Fallback Rules

- If the API returns `{}` or misses the target, retry once with a cleaner canonical Chinese name (strip suffixes like `"音色"`, `"声音"`, or `"RVC"`).
- For ACGN square portraits or anime trait tags, pair with `moegirl` or fall back to `anilist`; leave the avatar empty cleanly if no reliable portrait is available.
