'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const src = fs.readFileSync('ui/app.js', 'utf8');
const ctx = {
  window: { addEventListener() {}, location: { href: 'http://localhost/' } },
  document: {
    addEventListener() {},
    getElementById() { return null; },
    querySelector() { return null; },
    querySelectorAll() { return []; },
  },
  navigator: {},
  localStorage: { getItem() { return null; }, setItem() {} },
  console,
  URL,
  URLSearchParams,
  setTimeout,
  clearTimeout,
};
vm.createContext(ctx);
vm.runInContext(src, ctx, { filename: 'ui/app.js' });

assert.equal(typeof ctx.empiricalKde01, 'function', 'empiricalKde01 must be top-level');
assert.equal(typeof ctx.splitViolinConfidenceStyle, 'function', 'splitViolinConfidenceStyle must be top-level');
assert.equal(typeof ctx.renderControlAlignedSplitViolinSvg, 'function', 'renderControlAlignedSplitViolinSvg must be top-level');
assert.equal(typeof ctx.renderControlDistributionViolinSvg, 'function', 'renderControlDistributionViolinSvg must be top-level');

const pts = ctx.empiricalKde01([0.2, 0.25, 0.3, 0.31]);
assert.ok(pts.length > 5 && Array.isArray(pts[0]), 'empiricalKde01 returns [x, y] tuples');

const ctrlSvg = ctx.renderControlDistributionViolinSvg([10, 12, 15, 16], 10, 20, '#22c55e', 0);
assert.match(ctrlSvg, /<path d="M /, 'control distribution violin renders a KDE path');
assert.doesNotMatch(ctrlSvg, /NaN/, 'control distribution violin must not contain NaN');

const splitSvg = ctx.renderControlAlignedSplitViolinSvg([0.2, 0.22, 0.25], [0.4, 0.45, 0.5], '#22c55e', 0.7);
assert.match(splitSvg, /<polygon points="/, 'split violin renders KDE polygons');
assert.doesNotMatch(splitSvg, /NaN/, 'split violin must not contain NaN');

// Median cost multiple: same-model is exact median token ratio; cross-model applies relative $/token pricing.
assert.equal(ctx.medianCostMultiple([200, 300, 400], 'claude-sonnet-5-5', [100, 150, 200], 'claude-sonnet-5-5'), 2);
assert.equal(ctx.medianCostMultiple([100, 100], 'claude-opus-5-5', [100, 100], 'claude-sonnet-5-5'), 5);
assert.equal(ctx.medianCostMultiple([0], 'no-llm-openalex-v1', [100, 200], 'claude-sonnet-5-5'), 0);

// Tight controlAlignedSpan eliminates dead space when CONTROL is near 0% (e.g. Q4 at 2%).
const q4Span = ctx.controlAlignedSpan([0.02]);
assert.ok(q4Span.maxLeft < 0.1 && q4Span.maxRight > 0.95, `expected tight span for 2% control, got ${JSON.stringify(q4Span)}`);
const q4Svg = ctx.renderControlAlignedSplitViolinSvg([0.02], [0.17], '#22c55e', 0.7, 380, 38, q4Span);
assert.doesNotMatch(q4Svg, /NaN/, 'Q4 tight-span split violin must not contain NaN');

console.log('violin_helpers: ok');
