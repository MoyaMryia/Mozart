---
name: github
display_name: GitHub
asset_kinds:
  - rvc
api_hosts:
  - api.github.com
download_hosts:
  - github.com
  - raw.githubusercontent.com
  - objects.githubusercontent.com
  - codeload.github.com
  - release-assets.githubusercontent.com
token_slot: github_token
rate_limit_rpm: 10
priority: 30
default_enabled: true
region: global
---

# GitHub RVC Weight Source

Secondary open-source repository and Release asset source. Use when `modelscope` and `huggingface` do not yield a suitable checkpoint, or to discover community RVC release packs and index repositories.

## Search and Inspection Endpoints

- Always include header `Accept: application/vnd.github+json` on API requests.
- Search repositories (keep queries focused and concise):
  `GET https://api.github.com/search/repositories?q=<keyword>+rvc&per_page=8`
  Read `items[]` (`full_name`, `html_url`, `description`, `stargazers_count`, `license.spdx_id`, `default_branch`).
- Inspect Releases FIRST (most binary `.pth`, `.index`, and `.zip` weights are attached to Releases rather than committed to git):
  `GET https://api.github.com/repos/{owner}/{repo}/releases?per_page=5`
  Read `assets[]` (`name`, `size`, `browser_download_url`) and `body` for RVC v2 / `f0` / sample-rate details.
- Inspect repository contents only when Releases have no weight assets or to locate README / model index lists:
  `GET https://api.github.com/repos/{owner}/{repo}/contents/{path}`
  Read `name`, `type`, `size`, `download_url`.

## Download URLs and Cross-Source Links

- Use `assets[].browser_download_url` (`https://github.com/{owner}/{repo}/releases/download/...`) or `download_url` (`https://raw.githubusercontent.com/...`).
- Release downloads redirect (`302`) to `objects.githubusercontent.com` or `release-assets.githubusercontent.com`; source archives redirect to `codeload.github.com`.
- If a repository README or index list links to weights hosted on ModelScope or Hugging Face, query those links via the `modelscope` or `huggingface` (`hf-mirror.com`) skill rather than scraping HTML pages.

## Rate Limit Backoff and Token Hint

- Unauthenticated GitHub Search API is strictly capped at **10 requests per minute** (core REST API at **60 requests per hour**).
- Limit searches to 1–2 targeted queries per turn and avoid deep recursive `/contents/` walks.
- If `403` or `429` rate-limit errors occur, stop querying GitHub for this turn, fall back to `modelscope` or `huggingface`, and explain in plain language that configuring an optional read-only GitHub token in settings raises the request limit.

## Selection Guidelines

- Prefer Release assets (`.zip` or `.pth` + `.index`) under `512 MiB` with clear RVC v2 + `f0` compatibility notes.
- Check the repo/release for a raster preview image (`.png`, `.jpg`, `.jpeg`, `.webp`; never `.svg`) before querying external avatar sources.
- Always surface `html_url`, repository owner, and license (`license.spdx_id` or README statement).
