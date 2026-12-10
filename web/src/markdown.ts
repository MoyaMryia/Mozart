/**
 * 零依赖、严格防 XSS 的轻量 Markdown 渲染器（仅用于 AI 找音色助手回复）。
 * 所有原始文本在输出前均经 HTML 转义；仅允许 `https://` 链接，禁止任何原始 HTML 注入。
 */

const HTML_ESCAPE_MAP: Record<string, string> = {
  '&': '&amp;',
  '<': '&lt;',
  '>': '&gt;',
  '"': '&quot;',
  "'": '&#39;',
};

export function escapeHtml(raw: string): string {
  return raw.replace(/[&<>"']/g, ch => HTML_ESCAPE_MAP[ch] ?? ch);
}

/**
 * 严格校验安全外链：仅允许 `https://` 协议且不含控制字符或引号。
 */
export function parseSafeHttpsUrl(raw: string): string | null {
  const trimmed = raw.trim();
  if (!/^https:\/\//i.test(trimmed)) return null;
  if (/[\s<>"'`\u0000-\u001f\u007f]/.test(trimmed)) return null;
  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol !== 'https:' || !parsed.hostname) return null;
    return parsed.href;
  } catch {
    return null;
  }
}

function findMatchingBracket(text: string, openIndex: number): number {
  let depth = 0;
  for (let i = openIndex; i < text.length; i++) {
    if (text[i] === '[') depth += 1;
    else if (text[i] === ']') {
      depth -= 1;
      if (depth === 0) return i;
    }
  }
  return -1;
}

function findMatchingParen(text: string, openIndex: number): number {
  let depth = 0;
  for (let i = openIndex; i < text.length; i++) {
    const ch = text[i];
    if (ch === '\n' || ch === '\r') return -1;
    if (ch === '(') depth += 1;
    else if (ch === ')') {
      depth -= 1;
      if (depth === 0) return i;
    }
  }
  return -1;
}

const TRAILING_PUNCT_RE = /[.,;:!?。，；：！？、】》」』\]]$/;

function trimAutolinkUrl(raw: string): { url: string; trailing: string } {
  let url = raw;
  let trailing = '';
  while (url.length > 8) {
    if (TRAILING_PUNCT_RE.test(url)) {
      trailing = url.slice(-1) + trailing;
      url = url.slice(0, -1);
      continue;
    }
    if (url.endsWith(')')) {
      const opens = (url.match(/\(/g) ?? []).length;
      const closes = (url.match(/\)/g) ?? []).length;
      if (closes > opens) {
        trailing = ')' + trailing;
        url = url.slice(0, -1);
        continue;
      }
    }
    break;
  }
  return { url, trailing };
}

function renderAnchor(href: string, labelHtml: string): string {
  return `<a href="${escapeHtml(href)}" target="_blank" rel="noopener noreferrer" class="finder-md-link">${labelHtml}</a>`;
}

function renderInline(text: string, allowLinks = true): string {
  let out = '';
  let i = 0;
  const len = text.length;

  while (i < len) {
    const ch = text[i];

    // 1. 行内代码 `code`（内部不做 Markdown 二次解析）
    if (ch === '`') {
      const end = text.indexOf('`', i + 1);
      if (end > i + 1) {
        const code = text.slice(i + 1, end);
        out += `<code>${escapeHtml(code)}</code>`;
        i = end + 1;
        continue;
      }
    }

    // 2. 加粗 **text**
    if (ch === '*' && text[i + 1] === '*') {
      const end = text.indexOf('**', i + 2);
      if (end > i + 2) {
        const inner = text.slice(i + 2, end);
        if (inner.trim().length > 0) {
          out += `<strong>${renderInline(inner, allowLinks)}</strong>`;
          i = end + 2;
          continue;
        }
      }
    }

    // 3. Markdown 链接 [label](url)
    if (allowLinks && ch === '[') {
      const labelEnd = findMatchingBracket(text, i);
      if (labelEnd > i + 1 && text[labelEnd + 1] === '(') {
        const urlEnd = findMatchingParen(text, labelEnd + 1);
        if (urlEnd > labelEnd + 2) {
          const label = text.slice(i + 1, labelEnd);
          const rawUrl = text.slice(labelEnd + 2, urlEnd);
          const safeHref = parseSafeHttpsUrl(rawUrl);
          if (safeHref) {
            out += renderAnchor(safeHref, renderInline(label, false));
          } else {
            out += escapeHtml(text.slice(i, urlEnd + 1));
          }
          i = urlEnd + 1;
          continue;
        }
      }
    }

    // 4. 裸 https:// 链接自动识别
    if (allowLinks && (ch === 'h' || ch === 'H') && text.slice(i, i + 8).toLowerCase() === 'https://') {
      const match = /^https:\/\/[^\s<>"'`\u0000-\u001f]+/i.exec(text.slice(i));
      if (match) {
        const { url, trailing } = trimAutolinkUrl(match[0]);
        const safeHref = parseSafeHttpsUrl(url);
        if (safeHref) {
          out += renderAnchor(safeHref, escapeHtml(url));
          out += escapeHtml(trailing);
          i += match[0].length;
          continue;
        }
      }
    }

    out += escapeHtml(ch);
    i += 1;
  }

  return out;
}

const HEADING_RE = /^#{1,4}\s+(.+)$/;
const UL_ITEM_RE = /^\s{0,3}(?:[-*•])\s+(.+)$/;
const OL_ITEM_RE = /^\s{0,3}\d+[.)]\s+(.+)$/;
const FENCE_RE = /^```/;

export function renderFinderMarkdown(raw: string): string {
  const normalized = raw.replace(/\r\n?/g, '\n');
  if (!normalized.trim()) return '';

  const lines = normalized.split('\n');
  const blocks: string[] = [];
  let i = 0;

  while (i < lines.length) {
    const line = lines[i];

    // 跳过空行
    if (!line.trim()) {
      i += 1;
      continue;
    }

    // 围栏代码块 ```
    if (FENCE_RE.test(line.trim())) {
      const codeLines: string[] = [];
      i += 1;
      while (i < lines.length && !FENCE_RE.test(lines[i].trim())) {
        codeLines.push(lines[i]);
        i += 1;
      }
      if (i < lines.length && FENCE_RE.test(lines[i].trim())) {
        i += 1;
      }
      blocks.push(`<pre class="finder-md-pre"><code>${escapeHtml(codeLines.join('\n'))}</code></pre>`);
      continue;
    }

    // 标题行（使用语义段落加粗，不破坏页面标题层级）
    const headingMatch = HEADING_RE.exec(line.trim());
    if (headingMatch) {
      blocks.push(`<p class="finder-md-heading"><strong>${renderInline(headingMatch[1].trim())}</strong></p>`);
      i += 1;
      continue;
    }

    // 无序列表
    if (UL_ITEM_RE.test(line)) {
      const items: string[] = [];
      while (i < lines.length) {
        const m = UL_ITEM_RE.exec(lines[i]);
        if (!m) break;
        items.push(`<li>${renderInline(m[1])}</li>`);
        i += 1;
      }
      blocks.push(`<ul>${items.join('')}</ul>`);
      continue;
    }

    // 有序列表
    if (OL_ITEM_RE.test(line)) {
      const items: string[] = [];
      while (i < lines.length) {
        const m = OL_ITEM_RE.exec(lines[i]);
        if (!m) break;
        items.push(`<li>${renderInline(m[1])}</li>`);
        i += 1;
      }
      blocks.push(`<ol>${items.join('')}</ol>`);
      continue;
    }

    // 普通段落：合并连续非块起始行
    const paraLines: string[] = [];
    while (i < lines.length) {
      const cur = lines[i];
      if (!cur.trim()) break;
      if (
        paraLines.length > 0
        && (FENCE_RE.test(cur.trim()) || HEADING_RE.test(cur.trim()) || UL_ITEM_RE.test(cur) || OL_ITEM_RE.test(cur))
      ) {
        break;
      }
      paraLines.push(renderInline(cur));
      i += 1;
    }
    blocks.push(`<p>${paraLines.join('<br>')}</p>`);
  }

  return blocks.join('');
}
