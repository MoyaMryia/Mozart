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
---

# GitHub RVC Weight Source

## Search and Inspection Endpoints

- Include header `Accept: application/vnd.github+json` on API calls.
- Search repositories:
  `GET https://api.github.com/search/repositories?q=<query>+rvc&per_page=10`
  Read `items[]` (`full_name`, `html_url`, `description`, `stargazers_count`, `license.spdx_id`, `default_branch`).
- Inspect Releases (preferred location for binary `.pth`, `.index`, and `.zip` assets):
  `GET https://api.github.com/repos/{owner}/{repo}/releases?per_page=5`
  Read `assets[]` (`name`, `size`, `browser_download_url`).
- Inspect repository contents (use empty `{path}` for root):
  `GET https://api.github.com/repos/{owner}/{repo}/contents/{path}`
  Read `name`, `type`, `size`, `download_url`.

## Download URLs

- Use `assets[].browser_download_url` (`https://github.com/{owner}/{repo}/releases/download/...`) or `download_url` (`https://raw.githubusercontent.com/...`).
- Release downloads redirect to `objects.githubusercontent.com` or `release-assets.githubusercontent.com`; source archives redirect to `codeload.github.com`.

## Rate Limit Awareness

- Unauthenticated GitHub Search API requests are strictly limited to **10 requests per minute** (and core REST API to 60 requests per hour).
- Keep search queries concise and avoid unnecessary directory traversal.
- If `403` or `429` is returned with rate-limit details, inform the user in plain language that GitHub temporarily throttled requests and suggest either switching to another source or adding an optional read-only GitHub token in settings.

## Selection Guidelines

- Prefer Release assets (`.zip` or `.pth` + `.index`) under `512 MiB` with clear RVC v2 + `f0` notes in the release body or README.
- Always present `html_url`, repository owner, and license (`license.spdx_id` or README statement).
