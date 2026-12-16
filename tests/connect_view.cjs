// Sign in / Sign up in the viewer: a top-right button opens a dialog with one tab per agent
// harness; each tab holds a concise 2-step pasteable block (Plugin + MCP recommended where supported,
// or MCP only) and one Copy button. No whoami or manual runner-token steps.
// The MCP URL comes from the server's protected-resource metadata (auth.resource), never from the page's source.
// Run: node tests/connect_view.cjs (tests/connect_view.rs runs it under cargo test).
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const appJs = fs.readFileSync('ui/app.js', 'utf8');
const html = fs.readFileSync('ui/index.html', 'utf8');
const ctx = vm.createContext({
  document: { addEventListener() {}, getElementById: () => null, querySelectorAll: () => [] },
  fetch: async () => ({ ok: true, status: 200, json: async () => ({}) }),
});
vm.runInContext(appJs, ctx);
const run = (code) => vm.runInContext(code, ctx);

(async () => {
  // The button: the header's last element (styles.css pins it to the top-right corner), labelled Sign in / Sign up,
  // opening a dialog.
  const header = html.slice(html.indexOf('<header class="topbar">'), html.indexOf('</header>'));
  assert.match(header, /<button id="connect-btn"[^>]*aria-haspopup="dialog"[^>]*>Sign in \/ Sign up<\/button>\s*$/);
  assert.match(fs.readFileSync('ui/styles.css', 'utf8'), /\.connect-btn \{\s*position: absolute;\s*top: 11px;\s*right: 20px;/);
  assert.match(html, /<dialog id="connect-dialog"[^>]*aria-labelledby="connect-title"/);
  assert.match(html, /<div id="connect-tabs"[^>]*role="tablist"/);

  // No host is written into the viewer: the URL is read from the server.
  for (const [name, text] of [['app.js', appJs], ['index.html', html]]) {
    assert.ok(!/example\.com|theorycraft\.[a-z]+\.io|localhost:\d|127\.0\.0\.1/.test(text), name + ' names no host');
  }

  // The harnesses, in order (plugin-capable harnesses first).
  const labels = run('CONNECT_HARNESSES.map((h) => h.label)');
  assert.deepEqual([...labels], ['Claude Code', 'Codex', 'Antigravity', 'Gemini CLI', 'Cursor', 'VS Code (Copilot)', 'Any MCP client']);

  const url = 'https://ledger.example/mcp';
  const origin = 'https://ledger.example';
  const signIn = run('CONNECT_SIGN_IN');

  // Plugin + MCP (default / recommended) for plugin-capable harnesses.
  const pluginExpect = {
    'claude-code': [
      'claude plugin marketplace add ' + origin + '/marketplace/claude/marketplace.json',
      'claude plugin install theorycraft@emcp-ledger',
      'claude mcp add --transport http theorycraft ' + url,
      'claude mcp login theorycraft',
    ],
    codex: [
      origin + '/marketplace/bundle.zip',
      'codex plugin marketplace add',
      'codex plugin add theorycraft@emcp-ledger',
      'codex mcp add theorycraft --url ' + url,
      'codex mcp login theorycraft',
    ],
    antigravity: [
      origin + '/marketplace/archives/theorycraft/0.1.0.zip',
      'agy plugin install',
      'agy mcp add --type http theorycraft ' + url,
      'Authenticate',
    ],
  };
  for (const [id, needles] of Object.entries(pluginExpect)) {
    const block = ctx.connectBlock(id, url, 'plugin');
    for (const n of needles) assert.ok(block.includes(n), id + ' (plugin) lacks: ' + n);
    assert.ok(block.includes(signIn), id + ': sign-in wording');
    assert.ok(!/whoami|create_api_token|\.config\/theorycraft\/token/i.test(block), id + ': no whoami or token talk');
    assert.ok(!/localhost|redirect|warning/i.test(block), id + ': no redirect or warning talk');
  }

  // MCP-only mode works for every harness, with no plugin commands and no whoami/token steps.
  const mcpExpect = {
    'claude-code': ['claude mcp add --transport http theorycraft ' + url, 'claude mcp login theorycraft'],
    codex: ['codex mcp add theorycraft --url ' + url, 'codex mcp login theorycraft'],
    antigravity: ['agy mcp add --type http theorycraft ' + url, 'Authenticate'],
    'gemini-cli': ['gemini mcp add --transport http theorycraft ' + url, '/mcp auth theorycraft'],
    cursor: ['~/.cursor/mcp.json', '"mcpServers"', '"theorycraft": {"url": "' + url + '"}'],
    vscode: ["code --add-mcp '{\"name\":\"theorycraft\",\"type\":\"http\",\"url\":\"" + url + "\"}'", '.vscode/mcp.json', 'Authenticate'],
    any: ['Streamable HTTP', 'protected-resource metadata'],
  };
  for (const [id, needles] of Object.entries(mcpExpect)) {
    const block = ctx.connectBlock(id, url, 'mcp');
    for (const n of needles) assert.ok(block.includes(n), id + ' (mcp) lacks: ' + n);
    assert.ok(!block.includes('/marketplace/'), id + ' (mcp) omits marketplace');
    assert.ok(block.includes(signIn), id + ': sign-in wording');
    assert.ok(!/whoami|create_api_token|\.config\/theorycraft\/token/i.test(block), id + ': no whoami or token talk');
    assert.ok(!/localhost|redirect|warning/i.test(block), id + ': no redirect or warning talk');
  }
  assert.equal(ctx.connectBlock('nope', url), '');

  // The sign-in wording lives in one place, so the broker is a one-line change.
  assert.equal(appJs.split(signIn).length, 2, 'CONNECT_SIGN_IN text appears once');
  assert.equal((appJs.match(/sign up or sign in/g) || []).length, 1);

  // The URL: auth.resource from the protected-resource metadata; without metadata (sign-in off), this origin's /mcp.
  const asked = [];
  const meta = await ctx.connectMcpUrl(async (p) => { asked.push(p); return { ok: true, json: async () => ({ resource: 'https://pub.example/mcp' }) }; }, 'http://127.0.0.1:9');
  assert.deepEqual({ ...meta }, { url: 'https://pub.example/mcp', signInOff: false });
  assert.deepEqual(asked, ['/.well-known/oauth-protected-resource']);
  const off = await ctx.connectMcpUrl(async () => ({ ok: false, status: 404, json: async () => ({}) }), 'http://127.0.0.1:9');
  assert.deepEqual({ ...off }, { url: 'http://127.0.0.1:9/mcp', signInOff: true });
  const down = await ctx.connectMcpUrl(async () => { throw new Error('offline'); }, 'http://h:1');
  assert.deepEqual({ ...down }, { url: 'http://h:1/mcp', signInOff: true });

  // Tabs and panels: one tab each, one selected, its panel shown, each panel one Copy button, plugin mode toggle on plugin harnesses.
  const tabs = ctx.connectTabsHtml('codex');
  assert.equal((tabs.match(/role="tab"/g) || []).length, 7);
  assert.equal((tabs.match(/aria-selected="true"/g) || []).length, 1);
  assert.match(tabs, /id="connect-tab-codex"[^>]*aria-selected="true"[^>]*tabindex="0"/);
  const panels = ctx.connectPanelsHtml('codex', url, 'plugin');
  assert.equal((panels.match(/role="tabpanel"/g) || []).length, 7);
  assert.equal((panels.match(/ hidden>/g) || []).length, 6);
  assert.match(panels, /id="connect-panel-codex" aria-labelledby="connect-tab-codex">/);
  assert.equal((panels.match(/data-connect-copy=/g) || []).length, 7);
  assert.equal((panels.match(/data-connect-mode="plugin"/g) || []).length, 3);
  assert.ok(panels.includes('&quot;theorycraft&quot;'), 'the block is escaped into the page');
  console.log('connect_view ok');
})().catch((e) => { console.error(e); process.exit(1); });
