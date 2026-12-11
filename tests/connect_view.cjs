// Sign in / Sign up in the viewer: a top-right button opens a dialog with one tab per agent
// harness; each tab holds one pasteable block (add the MCP server, sign in, whoami, runner token) and one Copy button.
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

  // The harnesses, in order.
  const labels = run('CONNECT_HARNESSES.map((h) => h.label)');
  assert.deepEqual([...labels], ['Claude Code', 'Codex', 'Gemini CLI', 'Cursor', 'VS Code (Copilot)', 'Antigravity', 'Any MCP client']);

  // Each block: the URL, the harness's own command, the sign-in, whoami, and the runner token stored once.
  const url = 'https://ledger.example/mcp';
  const expect = {
    'claude-code': ['claude mcp add --transport http theorycraft ' + url, 'claude mcp login theorycraft', '/mcp'],
    codex: ['codex mcp add theorycraft --url ' + url, 'codex mcp login theorycraft'],
    'gemini-cli': ['gemini mcp add --transport http theorycraft ' + url, '/mcp auth theorycraft'],
    cursor: ['~/.cursor/mcp.json', '"mcpServers"', '"theorycraft": {"url": "' + url + '"}'],
    vscode: ["code --add-mcp '{\"name\":\"theorycraft\",\"type\":\"http\",\"url\":\"" + url + "\"}'", '.vscode/mcp.json', 'Authenticate'],
    antigravity: ['agy mcp add --type http theorycraft ' + url, 'Authenticate'],
    any: ['Streamable HTTP', 'registers itself'],
  };
  const signIn = run('CONNECT_SIGN_IN');
  for (const [id, needles] of Object.entries(expect)) {
    const block = ctx.connectBlock(id, url);
    assert.ok(block.includes('MCP server URL: ' + url), id + ': the URL');
    for (const n of needles) assert.ok(block.includes(n), id + ' lacks: ' + n);
    assert.ok(block.includes(signIn), id + ': the sign-in wording');
    assert.match(block, /call the theorycraft whoami tool\. It must answer authenticated: true/);
    assert.match(block, /create_api_token/);
    assert.match(block, /~\/\.config\/theorycraft\/token with mode 600/);
    assert.match(block, /Never show the token/);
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

  // Tabs and panels: one tab each, one selected, its panel shown, each panel one Copy button.
  const tabs = ctx.connectTabsHtml('codex');
  assert.equal((tabs.match(/role="tab"/g) || []).length, 7);
  assert.equal((tabs.match(/aria-selected="true"/g) || []).length, 1);
  assert.match(tabs, /id="connect-tab-codex"[^>]*aria-selected="true"[^>]*tabindex="0"/);
  const panels = ctx.connectPanelsHtml('codex', url);
  assert.equal((panels.match(/role="tabpanel"/g) || []).length, 7);
  assert.equal((panels.match(/ hidden>/g) || []).length, 6);
  assert.match(panels, /id="connect-panel-codex" aria-labelledby="connect-tab-codex">/);
  assert.equal((panels.match(/data-connect-copy=/g) || []).length, 7);
  assert.ok(panels.includes('&quot;theorycraft&quot;'), 'the block is escaped into the page');
  console.log('connect_view ok');
})().catch((e) => { console.error(e); process.exit(1); });
