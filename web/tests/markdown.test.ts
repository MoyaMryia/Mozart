import { describe, expect, it } from 'vitest';
import { escapeHtml, parseSafeHttpsUrl, renderFinderMarkdown } from '../src/markdown';

describe('安全轻量 Markdown 渲染器', () => {
  it('渲染段落、换行、标题、加粗、行内代码、代码块与有序/无序列表', () => {
    const md = [
      '## 推荐候选',
      '',
      '找到 **2 个** 匹配度高的音色，默认权重文件为 `voice_48k.pth`。',
      '第二行继续说明。',
      '',
      '- **候选 A**：清亮女声',
      '- 候选 B：带 `.index` 索引',
      '',
      '1. 先预检采样率',
      '2. 再补配头像',
      '',
      '```',
      'model_id: demo-voice',
      '```',
    ].join('\n');

    const html = renderFinderMarkdown(md);
    expect(html).toContain('<p class="finder-md-heading"><strong>推荐候选</strong></p>');
    expect(html).toContain('<p>找到 <strong>2 个</strong> 匹配度高的音色，默认权重文件为 <code>voice_48k.pth</code>。<br>第二行继续说明。</p>');
    expect(html).toContain('<ul><li><strong>候选 A</strong>：清亮女声</li><li>候选 B：带 <code>.index</code> 索引</li></ul>');
    expect(html).toContain('<ol><li>先预检采样率</li><li>再补配头像</li></ol>');
    expect(html).toContain('<pre class="finder-md-pre"><code>model_id: demo-voice</code></pre>');
  });

  it('安全渲染 https 链接（Markdown 语法与裸链接），并附加 noopener noreferrer', () => {
    const html = renderFinderMarkdown(
      '来源：[ModelScope 仓库](https://www.modelscope.cn/models/demo/voice?tab=files&v=1)，或直接访问 https://hf-mirror.com/demo/repo_(v2)。',
    );
    expect(html).toContain(
      '<a href="https://www.modelscope.cn/models/demo/voice?tab=files&amp;v=1" target="_blank" rel="noopener noreferrer" class="finder-md-link">ModelScope 仓库</a>',
    );
    expect(html).toContain(
      '<a href="https://hf-mirror.com/demo/repo_(v2)" target="_blank" rel="noopener noreferrer" class="finder-md-link">https://hf-mirror.com/demo/repo_(v2)</a>。',
    );
  });

  it('严格拦截 XSS 载荷与不安全协议链接，零原始 HTML 注入', () => {
    const vectors = [
      '<script>alert(1)</script>',
      '<img src=x onerror="alert(1)">',
      '<svg onload=alert(1)>',
      '**[点我](javascript:alert(1))**',
      '[数据](data:text/html,<script>alert(1)</script>)',
      '[明文](http://insecure.example.com/model.pth)',
      '[注入](https://example.com/" onmouseover="alert(1))',
      '`<img src=x onerror=alert(1)>`',
    ].join('\n\n');

    const html = renderFinderMarkdown(vectors);
    expect(html).not.toContain('<script');
    expect(html).not.toContain('<img');
    expect(html).not.toContain('<svg');
    expect(html).not.toContain('<a ');
    expect(html).toContain('&lt;script&gt;alert(1)&lt;/script&gt;');
    expect(html).toContain('<code>&lt;img src=x onerror=alert(1)&gt;</code>');

    // 解析进真实 DOM 容器，验证零脚本/外链/事件处理器属性。
    const container = document.createElement('div');
    container.innerHTML = html;
    expect(container.querySelectorAll('script, img, svg, iframe, a')).toHaveLength(0);
    for (const el of container.querySelectorAll('*')) {
      for (const attr of [...el.attributes]) {
        expect(attr.name.toLowerCase().startsWith('on')).toBe(false);
      }
    }
  });

  it('parseSafeHttpsUrl 仅放行合法 https URL，流式未闭合标记安全降级', () => {
    expect(parseSafeHttpsUrl('https://example.com/a')).toBe('https://example.com/a');
    expect(parseSafeHttpsUrl('http://example.com/a')).toBeNull();
    expect(parseSafeHttpsUrl('javascript:alert(1)')).toBeNull();
    expect(parseSafeHttpsUrl('https://example.com/a"b')).toBeNull();
    expect(escapeHtml(`a&b<c>"d"'e'`)).toBe('a&amp;b&lt;c&gt;&quot;d&quot;&#39;e&#39;');

    const partial = renderFinderMarkdown('正在输出 **未闭合加粗 与 `未闭合代码 和 *.pth');
    expect(partial).toContain('正在输出 **未闭合加粗 与 `未闭合代码 和 *.pth');
    expect(partial).not.toContain('<strong>');
    expect(partial).not.toContain('<code>');
  });
});
