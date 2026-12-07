// Exercise direct question navigation without a browser.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import { test } from 'node:test';

const source = readFileSync(new URL('../assets/ui/app.js', import.meta.url), 'utf8');
const html = readFileSync(new URL('../assets/ui/index.html', import.meta.url), 'utf8');
const css = readFileSync(new URL('../assets/ui/app.css', import.meta.url), 'utf8');

test('question navigation focuses the named card even when it has no panel', () => {
  const focusSource = source.slice(source.indexOf('function focusFirstAsk()'), source.indexOf('/* When the standing chat'));
  let focused = false;
  let scrolled = false;
  const card = { dataset: { questionId: 'q1' }, querySelector: () => ({ focus() { focused = true; } }), scrollIntoView() { scrolled = true; } };
  runInNewContext(`${focusSource}\nfocusFirstAsk();`, {
    state: { route: { name: 'questions', id: 'q1' } },
    document: { activeElement: null }, requestAnimationFrame: (f) => f(),
    $: () => ({ querySelectorAll: () => [card] }),
  });
  assert.equal(focused, true);
  assert.equal(scrolled, true);
});

test('an expired question link never focuses an unrelated open question', () => {
  const focusSource = source.slice(source.indexOf('function focusFirstAsk()'), source.indexOf('/* When the standing chat'));
  runInNewContext(`${focusSource}\nfocusFirstAsk();`, {
    state: { route: { name: 'questions', id: 'gone' } },
    document: { activeElement: null }, requestAnimationFrame: (f) => f(),
    $: () => ({ querySelectorAll: () => [], querySelector() { assert.fail('must not select an unrelated question'); } }),
  });
});

test('the notification centre is absent from client, markup and styles', () => {
  for (const gone of ['/api/notifications', 'loadNotifications', 'renderNotifications', 'renderBell', 'notifications_rev', 'notifications_unread', 'view-notifications']) {
    for (const asset of [source, html, css]) assert.ok(!asset.includes(gone), gone);
  }
  assert.ok(!html.includes('id="bell"') && !html.includes('#/notifications'));
  assert.doesNotMatch(css, /\.notices\b|\.notice-actions\b|\.bell\b/);
});
