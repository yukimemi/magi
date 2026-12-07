/* magi observation deck — the whole client.
 *
 * No framework and no build step, because magi ships as one Rust binary and
 * these three files are compiled into it with include_str!. A toolchain here
 * would mean a toolchain in `cargo install magi-cli`.
 *
 * Live updates come from the SSE stream at /api/events, which announces the
 * queue and run revisions. Timers are not the mechanism: the only interval in
 * this file re-reads /api/health, because a daemon that dies stops writing its
 * heartbeat and stops emitting revisions, so its death is only ever visible by
 * asking. Everything else reacts to `change`.
 *
 * All DOM is built with createElement and textContent. Nothing from the API is
 * ever interpolated into markup: a task instruction is arbitrary operator text
 * and a review finding is arbitrary agent text.
 */

/* ---- endpoints --------------------------------------------------------- *
 * Written out once so the frozen contract is checkable against one block. */
const API = {
  health: "/api/health",
  runs: (limit) => `/api/runs?limit=${limit}`,
  run: (id) => `/api/runs/${encodeURIComponent(id)}`,
  deleteRun: (id) => `/api/runs/${encodeURIComponent(id)}`,
  foldRun: (id) => `/api/runs/${encodeURIComponent(id)}/fold`,
  foldMergedRun: (id) => `/api/runs/${encodeURIComponent(id)}/fold-merged`,
  resumeRun: (id) => `/api/runs/${encodeURIComponent(id)}/resume`,
  report: (id) => `/api/runs/${encodeURIComponent(id)}/report`,
  graftDiff: (id) => `/api/runs/${encodeURIComponent(id)}/graft.diff`,
  seatEvidence: (id) => `/api/runs/${encodeURIComponent(id)}/seat-evidence`,
  seatDiff: (id, head) => `/api/runs/${encodeURIComponent(id)}/seat-evidence/${encodeURIComponent(head)}`,
  reportJson: (id) => `/api/runs/${encodeURIComponent(id)}/report.json`,
  queue: "/api/queue",
  dependencies: "/api/dependencies",
  search: (scope, q) => `/api/search?scope=${scope}&q=${encodeURIComponent(q)}`,
  task: (id) => `/api/queue/${encodeURIComponent(id)}`,
  /* Aggregated over every readable run plus the live queue — the same
     numbers `magi stats` prints, reused rather than recomputed here. */
  stats: "/api/stats",
  settings: "/api/settings",
  settingsRoles: "/api/settings/roles",
  deleteTask: (id) => `/api/queue/${encodeURIComponent(id)}`,
  hold: (id) => `/api/queue/${encodeURIComponent(id)}/hold`,
  reassign: (id) => `/api/queue/${encodeURIComponent(id)}/reassign`,
  release: (id) => `/api/queue/${encodeURIComponent(id)}/release`,
  attemptLimit: (id) => `/api/queue/${encodeURIComponent(id)}/attempt-limit`,
  implementers: (id) => `/api/queue/${encodeURIComponent(id)}/implementers`,
  urgent: (id) => `/api/queue/${encodeURIComponent(id)}/urgent`,
  immediate: (id) => `/api/queue/${encodeURIComponent(id)}/immediate`,
  priority: (id) => `/api/queue/${encodeURIComponent(id)}/priority`,
  editTask: (id) => `/api/queue/${encodeURIComponent(id)}/edit`,
  doneTask: (id) => `/api/queue/${encodeURIComponent(id)}/done`,
  reopenTask: (id) => `/api/queue/${encodeURIComponent(id)}/reopen`,
  decisions: "/api/decisions",
  questions: "/api/questions",
  notifications: "/api/notifications",
  notificationsReadAll: "/api/notifications/read-all",
  notificationRead: (id) => `/api/notifications/${encodeURIComponent(id)}/read`,
  notificationDismiss: (id) => `/api/notifications/${encodeURIComponent(id)}/dismiss`,
  answer: (id) => `/api/questions/${encodeURIComponent(id)}/answer`,
  questionSay: (id) => `/api/questions/${encodeURIComponent(id)}/say`,
  questionConsult: (id) => `/api/questions/${encodeURIComponent(id)}/consult`,
  /* Agent-authored HTML, served by its own endpoint so it lands in a
     sandboxed frame of its own document rather than in this one. */
  /* Ends in a filename on purpose: a panel references its attachments by bare
     name, and a document served at `.../panel` would resolve `shot.png` to
     `.../shot.png`, which is not where the assets are. `base-uri 'none'`
     forbids fixing that from inside the frame, which is why it is fixed here. */
  panel: (id) => `/api/questions/${encodeURIComponent(id)}/panel/index.html`,
  talks: "/api/talks",
  talk: (id) => `/api/talks/${encodeURIComponent(id)}`,
  talkSay: (id) => `/api/talks/${encodeURIComponent(id)}/say`,
  talkLive: (id) => `/api/talks/${encodeURIComponent(id)}/live`,
  talkStop: (id) => `/api/talks/${encodeURIComponent(id)}/stop`,
  talkPending: (id) => `/api/talks/${encodeURIComponent(id)}/pending`,
  talkPendingResume: (id) => `/api/talks/${encodeURIComponent(id)}/pending/resume`,
  talkPendingClear: (id) => `/api/talks/${encodeURIComponent(id)}/pending/clear`,
  talkPendingEdit: (id) => `/api/talks/${encodeURIComponent(id)}/pending/edit`,
  talkClose: (id) => `/api/talks/${encodeURIComponent(id)}/close`,
  talkPersona: (id) => `/api/talks/${encodeURIComponent(id)}/persona`,
  talkImplementers: (id) => `/api/talks/${encodeURIComponent(id)}/implementers`,
  talkAgent: (id) => `/api/talks/${encodeURIComponent(id)}/agent`,
  talkReopen: (id) => `/api/talks/${encodeURIComponent(id)}/reopen`,
  talkDelete: (id) => `/api/talks/${encodeURIComponent(id)}`,
  /* One image, uploaded the moment it is picked/pasted/dropped - well before
     Send exists to tap - and referenced by the id this route hands back.
     `say` never carries bytes of its own. */
  talkAttachmentPost: (id) => `/api/talks/${encodeURIComponent(id)}/attachments`,
  talkAttachment: (id, att) => `/api/talks/${encodeURIComponent(id)}/attachments/${encodeURIComponent(att)}`,
  /* Local checkouts under `[repos] roots`, for the "start a conversation"
     repository picker. `?refresh=1` bypasses the server's cache regardless of
     its TTL. */
  repos: "/api/repos",
  reposRefresh: "/api/repos?refresh=1",
  /* The loop itself: GET reports it, POST {running} starts or stops the one
     inside this server. */
  loop: "/api/loop",
  upgrade: "/api/upgrade",
  events: "/api/events",
};

const RUN_LIMIT = 50;
/* The daemon's own file is refreshed every 5s and is treated as dead at 30s,
   so asking twice per staleness window is enough to never show a false
   "running" for long. */
const HEALTH_MS = 10000;
/* How long this page keeps saying "stopping" on the strength of its own
   request alone. A stop asked of an idle loop lands within one 5s poll and
   the next view reports it, so this only has to outlast that \u2014 and it
   must not be forever, or a request the server dropped would leave a strip
   promising a stop that is never coming and no control to retry with. */
const STOP_ASK_MS = 20000;
/* How long a specific announcement holds the live region against the generic
   "Updated." that follows a refresh. Long enough to cover the refresh a
   change of state triggers, short enough that the next real refresh is still
   announced. */
const QUIET_HOLD_MS = 4000;

/* Stages `health.upgrade.stage` can be while something is actually moving -
   everything between "the binary is being replaced" and "the address has
   been handed to the successor". Not `done` or `failed`: those are the two
   ways an upgrade stops moving. */
const UPGRADE_BUSY_STAGES = new Set(["downloading", "replaced", "parking", "restarting"]);
/* Detached restarts do not wait for task/chat nodes. Legacy parking remains
   readable during the first migration, but new restarts should be prompt. */
const UPGRADE_WAIT_LIMIT_MS = 5 * 60 * 1000;

/* How long a background health poll may keep failing at the network level
   before the page says it cannot reach magi. A phone drops the network in a
   tunnel, and the first fetch after unlocking runs before the radio is back;
   by the time anyone taps something it has recovered. Both limits must be
   passed: failed polls count once per health load (never per parallel
   loader), and the time runs from the first failure. */
const UNREACHABLE_GRACE_MS = 18 * 1000;
const UNREACHABLE_GRACE_FAILURES = 2;

/* ---- status vocabulary ------------------------------------------------- *
 * Every status carries a glyph as well as a colour. `stalled` additionally
 * gets a hatched, double-bordered chip in CSS: a panel that collapsed on
 * quota reached no verdict, and must never be skimmable as a `ready`. */
const PHASES = ["prep", "implementing", "judging", "deliberating", "voting", "reviewing", "gating"];

const RUN_STATUS = {
  prep:         { glyph: "\u25cc", tone: "ink" },
  implementing: { glyph: "\u25b8", tone: "blue", flight: true },
  judging:      { glyph: "\u25b8", tone: "blue", flight: true },
  deliberating: { glyph: "\u25b8", tone: "blue", flight: true },
  voting:       { glyph: "\u25b8", tone: "blue", flight: true },
  reviewing:    { glyph: "\u25b8", tone: "blue", flight: true },
  gating:       { glyph: "\u25b8", tone: "blue", flight: true },
  merged:       { glyph: "\u25c6", tone: "gold", note: "Winner merged." },
  ready:        { glyph: "\u25c7", tone: "teal", note: "Winner passed the gate. Merge was not requested." },
  /* Same underlying `status: "ready"` as above, but `[merge] mode = "none"`
     left it there by design: nobody will ever land this branch for you, not
     even the PR-polling watcher that other "ready" runs may still be headed
     through. Shown instead of the plain `ready` chip whenever the summary's
     `unmerged_by_design` says so \u2014 see `updateRunCard` / `renderRunDetail` \u2014
     so the two cannot be told apart only by reading the note underneath. */
  unmerged:     { glyph: "\u2296", tone: "ink", note: "Review and gate passed, but merge mode is \"none\": this branch is left unmerged by design and nothing will land it automatically." },
  /* Neither of these names a cause. A stall has several, and the run's own
     last line — shown for finished runs too — says which one it was; quota
     losses are counted separately above, from `losses`, so a note that
     assumed them contradicted the card it sat on. */
  stalled:      { glyph: "\u26a0", tone: "rust", note: "The judging panel never reached a quorum, so no verdict was recorded. The work is kept." },
  blocked:      { glyph: "\u2298", tone: "rust", note: "magi stopped short of merging." },
  /* Stopped intentionally at a node boundary or approval point. Nothing failed
     and the next loop iteration resumes it automatically; neutral ink tone. */
  parked:       { glyph: "\u2016", tone: "ink",  note: "Parked at a node boundary. Nothing failed; the next loop resumes the same run." },
  /* Derived from a confirmed-dead driver, not from elapsed time. The saved
     graph status says where its process stopped; this is the actionable fact:
     nobody is currently moving it, so it must not sit under In flight. */
  stale:        { glyph: "\u26a0", tone: "rust", note: "The process driving this run exited. Nothing is running; resume it to continue." },
  failed:       { glyph: "\u2715", tone: "ink",  note: "The graph could not complete." },
  /* Not a failure: every candidate wrote nothing, but every one of them said
     why in a way that survived the adoption guard \u2014 same neutral `ink` as
     `unmerged`, never `failed`'s tones, so a glance does not read this as the
     agent breaking. magi has not confirmed the claim itself, which is why the
     task still sits held for a human rather than closing on its own. */
  verified_noop: { glyph: "\u2713", tone: "ink", note: "Every candidate reported, with evidence, that no code change was needed \u2014 the task's request was already satisfied elsewhere. magi has not verified the claim itself; check the candidate's evidence before closing the task." },
  /* Rewritten in place, after the fact, by `daemon::supersede_prior_runs`
     once a later attempt at the same task actually finished it \u2014 this run's
     own `blocked`/`stalled` no longer needs anyone's attention. Muted `ink`,
     same family as `unmerged`/`verified_noop`: nothing here is a failure. */
  /* Written by `graph::Runner::sync_to_base` when every commit the winner
     adds is already on the base under other commit ids (another task
     re-landed it). Terminal and not a failure, and not "merged": this run
     landed nothing. The run's events name the base commits. */
  already_in_base: { glyph: "\u2296", tone: "ink", note: "This change is already in the base under other commits (another task landed it). Nothing is left to land, and any pull request for it was closed." },
  superseded:   { glyph: "\u2296", tone: "ink", note: "A later attempt at the same task already finished it. This run's own result no longer needs attention." },
  /* Derived from RunSummary.waiting rather than trusted from the status
     string: the run parked in some node and the summary still names it. */
  waiting:      { glyph: "?", tone: "wait", note: "An agent stopped to ask you something. Nothing in this run moves until it is answered." },
};

const TASK_STATUS = {
  queued:  { glyph: "\u25cc", tone: "ink" },
  running: { glyph: "\u25b8", tone: "blue", flight: true },
  done:    { glyph: "\u25c6", tone: "gold" },
  failed:  { glyph: "\u2715", tone: "rust" },
  parked:  { glyph: "\u2016", tone: "ink", note: "Parked at a node boundary. Nothing failed; the next loop resumes the same run." },
  held:    { glyph: "\u2016", tone: "rust", note: "Held. This task will not be claimed until it is released." },
  /* Waiting on another task or an unanswered question - see `Task::blocked_by`.
     Set and cleared by the daemon, never by hand, which is why there is no
     hold-style action for it here. */
  blocked: { glyph: "\u2298", tone: "rust", note: "Blocked. Waiting on another task or question to resolve." },
};

/* An unanswered question is the only state in the product that a human, and
   only a human, can clear. `open` therefore borrows the same ringed gold as a
   waiting run, and `answered` reads as settled rather than successful \u2014 a
   decision is not a win. */
const QUESTION_STATUS = {
  open:      { glyph: "?", tone: "wait" },
  answered:  { glyph: "\u2713", tone: "teal" },
  abandoned: { glyph: "\u2296", tone: "ink" },
};

/* The standing chat only ever has two states - see `talk::TalkStatus` - so
   there is no third entry here for a filed or abandoned conversation. */
const TALK_STATUS = {
  open:   { glyph: "\u25cc", tone: "blue" },
  closed: { glyph: "\u2296", tone: "ink" },
};

/* The graph node the land loop asks its approval question from. Keyed on the
   node rather than on the summary text, and confirmed against the choice
   pair, because a routine question that happened to offer "merge" must not
   inherit the two-step guard and a real merge approval must never miss it. */
const MERGE_NODE = "land-approval";

/* Check state on the pull request the land loop is watching. `red` is
   deliberately not called a failure: the loop answers it with another fixer
   round, and the word for that is in landNote() below. Pending carries no
   glyph because CSS spins its ring \u2014 it is the one state that resolves
   without anybody doing anything. */
const CHECKS = {
  pending: { glyph: "",        word: "checks running" },
  green:   { glyph: "\u2713",  word: "checks green" },
  red:     { glyph: "\u2715",  word: "checks red" },
  unknown: { glyph: "\u2013",  word: "checks unknown" },
};

/* A pull request closed without merging is a problem; merged is the verdict
   colour; open is simply where it is. */
const PR_TONE = { open: "ink", merged: "gold", closed: "rust" };

/* Open first, then settled, newest first inside each group. The server sends
   this order already; it is applied again locally so an answer reflected
   before the next revision lands in the right place. */
const ASK_ORDER = { open: 0, answered: 1, abandoned: 2 };

const SEV_RANK = { blocker: 3, major: 2, minor: 1, nit: 0 };

/* ---- tiny DOM layer ---------------------------------------------------- */
const $ = (id) => document.getElementById(id);

function el(tag, props, ...kids) {
  const node = document.createElement(tag);
  if (props) {
    for (const [key, value] of Object.entries(props)) {
      if (value === null || value === undefined || value === false) continue;
      if (key === "class") node.className = value;
      else if (key === "text") node.textContent = value;
      else if (key.startsWith("on")) node.addEventListener(key.slice(2), value);
      else node.setAttribute(key, value === true ? "" : String(value));
    }
  }
  append(node, kids);
  return node;
}

/* Where a task's source lives, as the API decided (`source_link`: `{kind,
   id, href}` or null). The href rule is Rust's alone; this only reads it, so
   the Queue card, the task page and the run page cannot disagree. */
function sourceLinkOf(x) {
  return x && x.source_link && x.source_link.href ? x.source_link : null;
}

/* An explicit "Open chat" control, only for a chat-filed source, for the
   surfaces that show no source label to link (the run page). A plain link:
   the hash change navigates, nothing here touches state or location. */
function openChatLink(link, extra) {
  if (!link || link.kind !== "chat") return null;
  return el("a", { class: `btn btn-quiet open-chat ${extra || ""}`.trim(), href: link.href, text: "Open chat" });
}

function svg(tag, props, ...kids) {
  const node = document.createElementNS("http://www.w3.org/2000/svg", tag);
  if (props) {
    for (const [key, value] of Object.entries(props)) {
      if (value === null || value === undefined || value === false) continue;
      if (key === "text") node.textContent = value;
      else node.setAttribute(key, String(value));
    }
  }
  append(node, kids);
  return node;
}

function append(node, kids) {
  for (const kid of kids.flat(4)) {
    if (kid === null || kid === undefined || kid === false || kid === "") continue;
    node.append(kid);
  }
}

/* Writing only on change keeps an SSE refresh from invalidating layout for
   rows whose text is identical, which is what keeps the list from jumping. */
function setText(node, value) {
  const next = value === null || value === undefined ? "" : String(value);
  if (node.textContent !== next) node.textContent = next;
}

/* Puts `value` into `node` as text nodes, URL anchors, and store-verified
   application references. Nodes only, never innerHTML, so the text cannot
   inject markup. Other schemes stay text. Trailing . , ; : and an unmatched ) are not part of the
   URL; backticks and quotes end it. `{ replace: true }` swaps the node's
   children and does nothing when the text is unchanged (keeps an SSE refresh
   from dropping a selection); the default appends. Do not mix with setText on
   one node. */
const URL_RE = /https?:\/\/[^\s<>"'`]+/gi;
function linkify(node, value, opts) {
  const text = value === null || value === undefined ? "" : String(value);
  const replace = Boolean(opts && opts.replace);
  if (replace && node.textContent === text) return node;
  const parts = [];
  let last = 0;
  for (const m of text.matchAll(URL_RE)) {
    let url = m[0];
    for (;;) {
      const tail = url[url.length - 1];
      if (".,;:".includes(tail)) url = url.slice(0, -1);
      else if (tail === ")" && url.split(")").length > url.split("(").length) url = url.slice(0, -1);
      else break;
    }
    let ok = false;
    try { ok = /^https?:$/.test(new URL(url).protocol); } catch (_) { ok = false; }
    if (!ok) continue;
    if (m.index > last) parts.push(referenceText(text.slice(last, m.index)));
    parts.push(el("a", { class: "text-link", href: url, target: "_blank", rel: "noopener noreferrer", text: url }));
    last = m.index + url.length;
  }
  if (last < text.length) parts.push(referenceText(text.slice(last)));
  if (replace) node.replaceChildren(...parts);
  else node.append(...parts);
  return node;
}

/* The server owns token boundaries and existence checks. Retain weak handles
   to decorated ranges so store revisions can recheck both missing and linked
   references. The server retires ranges without ID candidates after their first
   check, so revisions never resend ordinary prose. A generation and contiguous-node
   check reject late responses; unchanged results preserve selection. Nothing here
   changes the route. */
const referenceRanges = new Set();
// Weak handles avoid retaining detached transcripts while timers are throttled.
const referencePending = new Map();
let referenceTimer = null;
let referenceFlight = null;
let referenceRefresh = false;
let referenceSweep = false;
let referenceEpoch = 0;
function referenceNodes(parts, styled) {
  return parts.map((part) => {
    const label = styled ? el("code", { text: part.text }) : document.createTextNode(part.text);
    return part.href ? el("a", { class: "text-link", href: part.href }, label) : label;
  });
}
function referenceText(text, code = false, href = null, styled = false) {
  text = String(text ?? "");
  if (text.length > 16000) {
    // Bound transport batches without cutting an ASCII token in half. A single
    // overlong token cannot itself be a stored id and remains literal.
    const fragment = document.createDocumentFragment();
    const tokenChar = (ch) => /[a-z0-9_@./-]/i.test(ch);
    let start = 0;
    while (start < text.length) {
      let end = Math.min(start + 16000, text.length);
      if (end < text.length) {
        while (end > start && tokenChar(text[end - 1])) end--;
        if (end === start) {
          end = start + 16000;
          while (end < text.length && tokenChar(text[end])) end++;
          fragment.append(document.createTextNode(text.slice(start, end)));
          start = end;
          continue;
        }
        if (end > start && /[\uDC00-\uDFFF]/.test(text[end])) end--;
      }
      fragment.append(referenceText(text.slice(start, end), code, null, styled));
      start = end;
    }
    return fragment;
  }
  const parts = [{ text, href }];
  const nodes = referenceNodes(parts, styled);
  if (text && text.length <= 16000) {
    const item = { nodes, text, code, styled, generation: 0, signature: JSON.stringify(parts) };
    nodes[0].referenceRange = item; // The DOM retains its range; the registry does not.
    item.handle = new WeakRef(item);
    referenceRanges.add(item.handle);
    referenceSweep = true;
    scheduleReferences();
    // Markdown internal links already carry a server-validated destination.
    // Watch for later store changes without repeating that initial resolution.
    if (!href) queueReference(item);
  }
  return nodes[0];
}
function currentReference(item) {
  const parent = item.nodes[0].parentNode;
  return parent && item.nodes[0].isConnected
    && item.nodes.every((node, i) => node.parentNode === parent && (!i || item.nodes[i - 1].nextSibling === node))
    && item.nodes.map((node) => node.textContent).join("") === item.text;
}
function scheduleReferences() {
  if (document.hidden || referenceTimer !== null || referenceFlight) return;
  if (!referenceRefresh && !referenceSweep && !referencePending.size) return;
  // Use a task while visible; hidden tabs retain coalesced work until resumed.
  referenceTimer = setTimeout(() => {
    referenceTimer = null;
    flushReferences();
  }, 0);
}
document.addEventListener("visibilitychange", () => {
  if (!document.hidden) scheduleReferences();
});
function queueReference(item) {
  referencePending.set(item.handle, ++item.generation);
  scheduleReferences();
}
function refreshReferences() {
  // Collapse revision bursts before walking the registry, not only before I/O.
  referenceEpoch++;
  referenceRefresh = true;
  scheduleReferences();
}
function flushReferences() {
  if (referenceFlight) return referenceFlight;
  referenceFlight = drainReferences().finally(() => {
    referenceFlight = null;
    if (referenceRefresh || referenceSweep || referencePending.size) scheduleReferences();
  });
  return referenceFlight;
}
async function drainReferences() {
  const yieldTask = () => new Promise(resolve => setTimeout(resolve, 0));
  const now = () => typeof performance === "undefined" ? Date.now() : performance.now();
  let scanned = 0, started = now();
  const shouldYield = () => ++scanned >= 128 || now() - started >= 8;
  const pause = async () => { await yieldTask(); scanned = 0; started = now(); };
  while (referenceRefresh || referenceSweep || referencePending.size) {
    if (document.hidden) return;
    if (referenceRefresh || referenceSweep) {
      const refresh = referenceRefresh;
      referenceRefresh = false;
      referenceSweep = false;
      for (const handle of referenceRanges) {
        const item = handle.deref();
        if (!item || !currentReference(item)) {
          referenceRanges.delete(handle);
          referencePending.delete(handle);
        } else if (refresh) queueReference(item);
        // Dead ranges and stale entries cost time too. Bound all scanning,
        // even when none of it produces a transport batch.
        if (shouldYield()) {
          await pause();
          if (document.hidden) {
            referenceRefresh ||= refresh;
            referenceSweep = true;
            return;
          }
        }
      }
    }
    const batch = [];
    let size = 0;
    for (const [handle, generation] of referencePending) {
      const item = handle.deref();
      if (item && batch.length && size + item.text.length * 3 > 65536) break;
      referencePending.delete(handle);
      if (item && generation === item.generation && currentReference(item)) {
        size += item.text.length * 3;
        batch.push({ item, generation });
      } else referenceRanges.delete(handle);
      if (shouldYield()) await pause();
      if (document.hidden || batch.length >= 64) break;
    }
    if (document.hidden) {
      for (const { item, generation } of batch) {
        if (!referencePending.has(item.handle)) referencePending.set(item.handle, generation);
      }
      return;
    }
    if (!batch.length) continue;
    const epoch = referenceEpoch;
    try {
      const results = await postJson("/api/references", batch.map(({ item }) => ({ text: item.text, code: item.code })));
      batch.forEach(({ item, generation }, i) => {
        if (referenceEpoch !== epoch || item.generation !== generation || !currentReference(item) || !results[i]) return;
        if (!results[i].watch) referenceRanges.delete(item.handle);
        const signature = JSON.stringify(results[i].parts);
        if (item.signature === signature) return;
        const nodes = referenceNodes(results[i].parts, item.styled);
        item.nodes[0].before(...nodes);
        for (const old of item.nodes) old.remove();
        item.nodes = nodes;
        item.signature = signature;
        nodes[0].referenceRange = item;
      });
    } catch (_) { /* Reference decoration is optional; keep the original text. */ }
    if (referenceRefresh || referenceSweep || referencePending.size) await pause();
  }
}

function setAttr(node, name, value) {
  if (value === null || value === undefined || value === false) {
    if (node.hasAttribute(name)) node.removeAttribute(name);
  } else if (node.getAttribute(name) !== String(value)) {
    node.setAttribute(name, String(value));
  }
}

function show(node, visible) {
  if (node.hidden === !visible) return;
  node.hidden = !visible;
}

function clear(node) {
  node.replaceChildren();
}

/* Marks every visible child but the last, so the CSS separator never leads a
   wrapped line or trails one on its own. */
function separate(container) {
  const visible = [...container.children].filter((child) => !child.hidden);
  visible.forEach((child, i) => setAttr(child, "data-sep", i < visible.length - 1 ? "1" : null));
}

/* A middot-separated row of small facts. Built here so no caller can forget
   the separators. */
function numbers(parts) {
  const row = el("div", { class: "cand-nums" }, parts.filter(Boolean).map((part) => el("span", { text: part })));
  separate(row);
  return row;
}

/* Keyed reconcile. Rows are reused by id and mutated in place, so an update
   arriving while the operator is reading does not reflow the page under their
   thumb or drop their scroll position. */
let incrementalListRender = false;

function syncList(parent, items, keyOf, create, update, inputsOf = (item) => [item]) {
  const existing = new Map();
  for (const child of parent.children) existing.set(child.dataset.key, child);

  let previous = null;
  for (const item of items) {
    const key = keyOf(item);
    let node = existing.get(key);
    if (node) {
      existing.delete(key);
    } else {
      node = create(item);
      node.dataset.key = key;
    }
    /* Ordinary renders also refresh dependencies outside the row (questions,
       search hits, read markers, timers). Delta renders preserve those inputs. */
    const inputs = inputsOf(item);
    if (!incrementalListRender || !node.listInputs
      || inputs.length !== node.listInputs.length
      || inputs.some((input, index) => input !== node.listInputs[index])) update(node, item);
    node.listInputs = inputs;
    const wanted = previous ? previous.nextSibling : parent.firstChild;
    if (node !== wanted) parent.insertBefore(node, wanted);
    previous = node;
  }
  for (const stale of existing.values()) stale.remove();
}

/* ---- formatting -------------------------------------------------------- */
const RELATIVE = new Intl.RelativeTimeFormat(undefined, { numeric: "auto" });
const ABSOLUTE = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" });
const CLOCK = new Intl.DateTimeFormat(undefined, { hour: "2-digit", minute: "2-digit", hour12: false });

function when(iso) {
  const at = Date.parse(iso);
  if (Number.isNaN(at)) return { text: "\u2014", title: "" };
  const seconds = (at - Date.now()) / 1000;
  const size = Math.abs(seconds);
  let text;
  if (size < 45) text = "just now";
  else if (size < 3600) text = RELATIVE.format(Math.round(seconds / 60), "minute");
  else if (size < 86400) text = RELATIVE.format(Math.round(seconds / 3600), "hour");
  else if (size < 6 * 86400) text = RELATIVE.format(Math.round(seconds / 86400), "day");
  else text = ABSOLUTE.format(at);
  return { text, title: ABSOLUTE.format(at) };
}

function clock(iso) {
  const at = Date.parse(iso);
  return Number.isNaN(at) ? "\u2014" : CLOCK.format(at);
}

/* Mirrors queue::short and run::short: the trailing segment of the id. */
const shortId = (id) => (typeof id === "string" && id.includes("-") ? id.split("-").pop() : id || "");

const plural = (n, one, many) => `${n} ${n === 1 ? one : many}`;

/* The one URL in this client that comes from the API rather than from this
   file. Everything else from a run record is rendered as text, which cannot
   execute; an href can, so a `javascript:` value in a run record would be a
   click away from running in the operator's session. Only the two schemes a
   forge actually serves are let through. */
function forgeUrl(value) {
  if (typeof value !== "string") return null;
  try {
    const url = new URL(value, location.origin);
    return url.protocol === "https:" || url.protocol === "http:" ? url.href : null;
  } catch {
    return null;   /* not a URL at all */
  }
}

const candTone = (index) => `var(--cand-${"abcde"[index % 5]})`;

function seconds(ms) {
  if (!ms) return null;
  return ms < 1000 ? `${ms}ms` : ms < 60000 ? `${(ms / 1000).toFixed(1)}s` : `${Math.round(ms / 60000)}m`;
}

/* ---- shared pieces ----------------------------------------------------- */
function chip(status, table) {
  const node = el("span", { class: "chip" });
  updateChip(node, status, table);
  return node;
}

function updateChip(node, status, table) {
  const meta = table[status] || { glyph: "\u25cc", tone: "ink" };
  setAttr(node, "data-status", status);
  setAttr(node, "data-glyph", meta.glyph);
  setAttr(node, "data-flight", meta.flight ? "1" : null);
  setText(node, status);
}

/* Preserve the mouse target across refreshes, including between press and
   release. Replacing a chip can discard the click even though its row survives. */
function setChip(slot, status, table) {
  if (slot.firstChild) updateChip(slot.firstChild, status, table);
  else slot.append(chip(status, table));
}

function toneOf(status, table) {
  return (table[status] || { tone: "ink" }).tone;
}

/* How many land rounds the loop has spent of its budget. Same vocabulary as
   the phase rail, because it is the same idea: a fixed number of steps and
   the one it is on. */
function roundRail(pr) {
  const rounds = Number(pr.rounds) || 0;
  const round = Number(pr.round) || 0;
  if (rounds <= 0) return null;
  // No fix round spent: an all-grey rail reads as "nothing happened", so the
  // caller says it in words (landRoundNote) instead.
  if (round <= 0) return null;
  // A stale open (see landView) is not a round in progress either.
  const settled = pr.state !== "open" || Boolean(pr.stale);
  const rail = el("div", {
    class: "phases",
    role: "img",
    "aria-label": `Land round ${round} of ${rounds}`,
  });
  for (let i = 1; i <= rounds; i += 1) {
    rail.append(el("span", {
      class: "phase",
      "data-round": i < round || (i === round && settled) ? "1" : null,
      "data-now": i === round && !settled ? "1" : null,
    }));
  }
  return rail;
}

/* The heading above the round rail. With no fix round spent there is no rail,
   so a settled PR says so in words; an open one leaves it to landNote(). */
function landRoundNote(pr) {
  const rounds = Number(pr.rounds) || 0;
  const round = Number(pr.round) || 0;
  if (rounds <= 0) return null;
  if (round >= 1) return `Land round ${round} of ${rounds}.`;
  if (pr.state === "open") return null;
  if (pr.state === "merged") return `No fix rounds needed (0 of ${rounds} used).`;
  return `No fix rounds spent (0 of ${rounds} used).`;
}

/* Declared ahead of `state` below on purpose: `state`'s own initializer calls
   loadCollapsed(), which reads these — and a `const` used before its
   declaration line throws (temporal dead zone), even from inside a function,
   the moment that function actually runs. That would have been swallowed by
   loadCollapsed()'s own try/catch and silently read back `{}` every time,
   which is indistinguishable from "localStorage denied" and just as wrong. */
const RUNS_COLLAPSE_KEY = "magi-runs-sections";
const QUEUE_COLLAPSE_KEY = "magi-queue-sections";
const TALK_READS_KEY = "magi-talk-reads";
const STATS_UNREADABLE_DISMISSED_KEY = "magi-stats-unreadable-dismissed";

/* ---- state ------------------------------------------------------------- */
const state = {
  route: { name: "runs", id: null },
  health: null,
  healthError: null,
  /* The last LoopView seen. Health carries one too; this is what a POST to
     /api/loop leaves behind, so the strip reflects a start or a stop before
     the next health tick. */
  loop: null,
  /* When this page's own stop request was accepted, in epoch millis, or 0.
     The server only reports `stopping` while a run is actually in flight: a
     loop asked to stop while idle answers "still running" and goes quiet a
     poll later, which without this looked like the tap had done nothing. */
  stopAskedAt: 0,
  runs: null,
  /* Which node of the Runs tree is narrowing the card list, or neither set
     when nothing is picked. Lives only in memory — reloading the page always
     starts from the unfiltered list, since a filter is a lens on what's on
     screen right now, not a saved view. */
  /* `status`, when set, narrows to one exact RunStatus string (e.g.
     "merged") regardless of section/repo — set by openRunsFiltered(), the
     stats page's KPI tiles' way of landing on the Runs view already
     narrowed to the bucket that was tapped. Independent of section/repo:
     picking a tree node or a stats tile each replace the other's pick
     rather than combining with it, so there is never a "these two disagree"
     empty state to explain. */
  runsFilter: { section: null, repo: null, status: null },
  /* Which state chip is picked above the Runs list. Lives only in memory for
     the same reason runsFilter does — a reload always starts from "active"
     rather than remembering "done" was picked last, since the whole point is
     that a fresh look at the deck defaults to what still needs attention. */
  runsStateFilter: "active",
  /* Open/closed per Runs section, restored from localStorage so a collapse
     survives a reload; defaults to open (see isSectionOpen()). */
  runsCollapsed: loadCollapsed(RUNS_COLLAPSE_KEY),
  queue: null,
  /* The last /api/stats answer, or null before the dashboard has ever been
     opened. Fetched lazily — see loadStats() and applyRevisions_() — rather
     than at boot alongside the other views: it parses every readable run on
     disk, and a phone that never opens the tab should not pay for that on
     every revision tick. */
  stats: null,
  statsQueue: null,
  /* The repository `/api/stats` is currently narrowed to (the raw path from
     `repos[].repo`, matched against `?repo=` exactly), or null for the
     all-repositories aggregate - the default. In-memory only, same as
     queueSearch: a reload starts back at the aggregate view. */
  statsRepo: null,
  /* Show agents that are no longer in the configured roster. */
  statsAll: false,
  /* Same idea for the Backlog's sections, kept separately since the two
     views don't share section keys or default open/closed state. */
  queueCollapsed: loadCollapsed(QUEUE_COLLAPSE_KEY),
  /* The Backlog's id search box. Lives only in memory, same reasoning as
     runsFilter above: a reload starts from the unfiltered backlog. */
  queueSearch: "",
  /* The Backlog toolbar's scope (section ± repo) and state chip. Memory only,
     like the Runs equivalents above: a reload starts from "active". */
  queueFilter: { section: null, repo: null },
  queueStateFilter: "active",
  /* Full-text search, one slot per page. `text` is what the box holds; the
     rest describes the last request: `status` is idle | loading | ok | error,
     `forText` the query the stored `hits` answer, `seq` the newest request
     or keystroke (an older reply is dropped), `timer` the debounce. */
  runsSearch: "",
  /* The Chat list's search box; same reasoning as queueSearch. */
  talksSearch: "",
  /* Whether the Chat list shows only unread conversations. Lives only in
     memory, same as talksSearch: a reload starts from the full list. */
  talksUnreadOnly: false,
  talksOwnerOnly: false,
  search: {
    runs: { status: "idle", forText: "", seq: 0, timer: null, hits: new Map(), total: 0, truncated: false, unreadable: 0, error: "" },
    tasks: { status: "idle", forText: "", seq: 0, timer: null, hits: new Map(), total: 0, truncated: false, unreadable: 0, error: "" },
    chats: { status: "idle", forText: "", seq: 0, timer: null, hits: new Map(), total: 0, truncated: false, unreadable: 0, error: "" },
  },
  /* `${query}\0${id}` of the last single-hit jump, so the immediate id
     match and the full-text reply for the same input do not jump twice.
     Background renders never jump. Reset when the query is cleared. */
  queueSearchJump: null,
  /* A task id to scroll to and flash the moment the Backlog can show it -
     set by applyRoute() when the hash names one (a Backlog card's
     permalink, or an existing `#/queue/<id>` bookmark) and consumed once by consumeQueueFocus(), which renderQueue()
     calls on every pass. Stays set across calls until state.queue has
     actually loaded, so a notification tapped before boot finishes still
     lands on its card once loadQueue() comes back. */
  queueFocus: null,
  /* The task id of a `#/queue/<id>` link the loaded Backlog has no card for,
     so renderQueue() can say so instead of showing the plain list as if
     nothing had been asked. Cleared when the card appears or the route
     moves on. */
  queueFocusMissing: null,
  /* A QUEUE_SECTIONS key to expand and scroll into view the moment the
     Backlog can show it - set by openQueueSectionFocus() (a stats queue
     tile's own navigation) and consumed once by consumeQueueSectionFocus(),
     which renderQueue() calls on every pass. Mirrors queueFocus above,
     including staying set until state.queue has loaded and surviving the
     stale-search-clear recursion - only cleared right before
     revealQueueSection() actually runs. */
  queueSectionFocus: null,
  detail: { id: null, run: null, report: null, reportView: null },
  /* The task page's own subject: { id, task } while on #/tasks/<id>. */
  taskDetail: { id: null, task: null, error: null },
  questions: null,
  /* The last /api/notifications answer: { unread, items }. */
  notices: null,
  /* Whether a question's panel endpoint actually answers. A sandboxed frame
     is opaque, so a 404 inside it is indistinguishable from a rendered
     panel; this is the answer to that, asked once per question. */
  panelOk: new Map(),
  talks: null,
  /* Newest agent-turn timestamp the operator has actually seen, per
     conversation id, kept in localStorage so unread badges survive a
     reload. A conversation absent from this map has never been opened, so
     every agent turn in it counts as unread. */
  talkReads: loadCollapsed(TALK_READS_KEY),
  talkReply: null,
  talkDetail: { id: null, talk: null, roster: [], personas: [] },
  /* Images picked, pasted or dropped for the *next* `talk-say`, not yet part
     of any turn. Each item is `{ localId, previewUrl, name, status,
     serverId, mime, bytes }` with `status` one of `"uploading"` /
     `"done"` / `"error"` - see `renderTalkThumbs`. */
  talkAttachments: { id: null, items: [] },
  talkStatusRequests: new Map(),
  talkStatusUpdates: new Map(),
  talkSubmissions: new Map(),
  /* Turns in flight, keyed by conversation id. The server allows one turn
     per conversation, not one per browser surface: an entry must never stop
     an unrelated conversation from sending. `target` is the transcript
     length that proves this browser's own turn landed; reconstructed waits
     use null and are cleared after a later transcript refresh sees the
     server's claim released. */
  talkWaits: new Map(),
  talkWaitTimer: null,
  /* Whether the current view was entered via a route change to the standing
     chat. Cleared after the first scroll, so a subsequent renderTalk() with
     the same turn count does not re-scroll. */
  openingTalk: false,
  /* Turn count from the previous renderTalk() call, used to detect new turns
     arriving while the conversation is already on screen. */
  prevTalkTurnCount: 0,
  rev: { queue: null, runs: null, questions: null, notifications: null, talks: null, loop: null },
  streamOpen: false,
  wrap: false,
  /* Report tab: show the raw text instead of the cards. */
  rawReport: false,
  /* The upgrade stage last rendered, so a transition into "done" can be told
     apart from just being on it already - the loop strip re-renders on every
     health poll, and only a transition is worth announcing. */
  lastUpgradeStage: null,
};

let fallbackTimer = null;
let nextTalkWaitGeneration = 1;

/* ---- transport --------------------------------------------------------- */
const conversationPriority = {
  active: 0, waiting: [], background: new Set(),
  begin() {
    this.active++;
    for (const controller of this.background) controller.abort();
    let ended = false;
    return () => {
      if (ended) return;
      ended = true;
      if (--this.active === 0) this.waiting.splice(0).forEach(resolve => resolve());
    };
  },
  async idle(signal) {
    if (signal?.aborted) throw signal.reason;
    if (!this.active) return;
    await new Promise((resolve, reject) => {
      const finish = () => { signal?.removeEventListener("abort", abort); resolve(); };
      const abort = () => {
        const index = this.waiting.indexOf(finish);
        if (index !== -1) this.waiting.splice(index, 1);
        reject(signal.reason);
      };
      this.waiting.push(finish);
      signal?.addEventListener("abort", abort, { once: true });
    });
  },
};

async function request(url, init) {
  const unbusy = pendingForRequest(init);
  let res;
  try {
    res = await fetch(url, init);
  } finally {
    unbusy();
  }
  if (!res.ok) {
    let details = {};
    let message = `${res.status} ${res.statusText || "request failed"}`;
    try {
      const raw = await res.text();
      try {
        const body = JSON.parse(raw);
        details = body || {};
        if (body && typeof body.error === "string") message = body.error;
      } catch {
        if (raw.trim()) message += `: ${raw.trim()}`;
      }
    } catch {
      /* A response body may itself be interrupted; retain the HTTP status. */
    }
    const error = new Error(message);
    error.status = res.status;
    error.retry_at = details.retry_at;
    error.retry_after_secs = details.retry_after_secs;
    if (error.retry_at == null) {
      const retry = res.headers.get("retry-after");
      if (retry && /^\d+$/.test(retry)) error.retry_at = Date.now() / 1000 + Number(retry);
      else if (retry && Number.isFinite(Date.parse(retry))) error.retry_at = Date.parse(retry) / 1000;
    }
    throw error;
  }
  return res;
}

const getJson = async (url, options) => {
  const background = /^\/api\/(health|talks(?:\/page)?)(?:[?]|$)/.test(url);
  if (!background) return request(url, options).then(r => r.json());
  for (;;) {
    await conversationPriority.idle(options?.signal);
    if (options?.signal?.aborted) throw options.signal.reason;
    if (conversationPriority.active) continue;
    const controller = new AbortController();
    const abort = () => controller.abort(options.signal.reason);
    options?.signal?.addEventListener("abort", abort, { once: true });
    conversationPriority.background.add(controller);
    try {
      return await request(url, { ...options, signal: controller.signal, priority: "low" }).then(r => r.json());
    } catch (error) {
      if (!controller.signal.aborted || options?.signal?.aborted) throw error;
    } finally {
      options?.signal?.removeEventListener("abort", abort);
      conversationPriority.background.delete(controller);
    }
  }
};
const getText = (url, options) => request(url, options).then((r) => r.text());

const postJson = (url, body) =>
  request(url, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body === undefined ? {} : body),
  }).then((r) => r.json());

const deleteReq = (url) => request(url, { method: "DELETE" });

/* An attachment upload: the raw bytes as the body, never JSON, so a picture
   is not paid for twice over by base64. `filename` is separate from
   `file.name` because a pasted clipboard image usually has none. */
const postBytes = (url, file, filename) =>
  request(url, {
    method: "POST",
    headers: {
      "content-type": file.type || "application/octet-stream",
      "x-filename": filename || file.name || "attachment",
    },
    body: file,
  }).then((r) => r.json());

/* ---- alert ------------------------------------------------------------- */
function fail(message, kind = null) {
  const box = $("alert");
  setText(box.querySelector(".alert-text"), message);
  setAttr(box, "data-kind", kind);
  show(box, true);
}

function ok() {
  /* Any successful fetch proves the network is back: the grace restarts. */
  resetUnreachable();
  show($("alert"), false);
}

/* When something specific was last announced. A refresh finishing says only
   "Updated.", and it was landing in the live region a fraction of a second
   after a sentence that mattered \u2014 "Loop stopped." \u2014 which for a
   screen reader means the sentence was never read at all. */
let saidAt = 0;

function announce(message) {
  saidAt = Date.now();
  setText($("live"), message);
}

/* A courtesy announcement: it is skipped rather than allowed to overwrite a
   specific one that is still being read. */
function announceQuietly(message) {
  if (Date.now() - saidAt < QUIET_HOLD_MS) return;
  setText($("live"), message);
}

/* ---- loop strip -------------------------------------------------------- *
 * The web controls an independent scheduler; execution workers outlive both.
 * The strip distinguishes dispatch being off from active work still running.
 * Only queue-owned task workers are affected by its explicit Park control.
 *
 * Every branch below ends in a sentence about whether anything is going to
 * happen, because that is the question being asked, and the states differ in
 * what the answer costs: `waiting` needs a tap, `stopping` needs patience,
 * and a loop this page does not own needs neither. */

/* Tasks the loop could claim right now, or null while the queue has not
   answered yet. Counted from the queue this page already holds rather than
   from health, because "off, with two tasks waiting" is the state that has to
   be right the moment it becomes true. */
function runnableTasks() {
  if (state.queue === null) return null;
  return state.queue.filter((task) => ["queued", "failed", "parked"].includes(task.status_str || task.status)).length;
}

/* Plain text without its final stop, so the completed-task tail stays part of
   the same sentence. Missing diagnostics must not imply an empty queue. */
function daemonIdleWording(dispatchWait, runnable) {
  if (dispatchWait == null) {
    if (runnable === 0) return "Nothing runnable in the queue";
    if (runnable === null) return "Queue state unavailable; dispatch diagnostic unavailable";
    return `${runnable} ${runnable === 1 ? "task" : "tasks"} queued, none started: dispatch diagnostic unavailable`;
  }
  const reasons = dispatchWait.reasons.map(({ reason, count }) => {
    let wording;
    switch (reason) {
      case "claim_unavailable": wording = "could not be claimed"; break;
      case "reread_failed": wording = "could not be reread"; break;
      case "no_longer_runnable": wording = "no longer runnable"; break;
      case "waiting_on_landing": wording = "waiting on landing"; break;
      case "cooling_down": wording = "cooling down"; break;
      case "ordinary_capacity": wording = "waiting for ordinary capacity"; break;
      case "urgent_capacity": wording = "waiting for urgent capacity"; break;
      case "interrupt_gate": wording = "waiting on interrupt gate"; break;
      default: wording = reason;
    }
    return `${count} ${wording}`;
  }).join(", ");
  return `${dispatchWait.runnable} ${dispatchWait.runnable === 1 ? "task" : "tasks"} queued, none started: ${reasons || "reasons not recorded"}`;
}

/* The run the loop is on, as a link when there is one to point at. `current`
   is a list — more than one entry when the loop's own concurrency (see
   `Config::daemon.max_concurrent_runs`) has more than one run going at once
   — and this always points at the first, which is what a caller wanting
   one representative run to link to means. */
function currentRunLink(daemon) {
  const id = daemon.current && daemon.current[0] && daemon.current[0].run;
  if (!id) return null;
  return el("a", {
    class: "daemon-run",
    href: `#/runs/${id}`,
    text: shortId(id),
    title: `run ${id}`,
  });
}

/* What starting the loop is about to do. Said in full next to the button
   rather than hidden behind a confirmation: starting is safe to repeat, but
   it opens an implementation competition, and an operator who did not know
   that would be surprised by the bill and not by the interface. */
function startCost(loop) {
  const mode = typeof loop.merge === "string" && loop.merge
    ? ` Merges as \u2018${loop.merge}\u2019.`
    : "";
  return `It claims the highest-priority task and runs an implementation competition, which spends agent calls.${mode}`;
}

/* Has `upgrade` been busy longer than this page is willing to wait quietly?
   See `UPGRADE_WAIT_LIMIT_MS` for why that ceiling is where it is. */
function upgradeOverdue(upgrade, reachable = true) {
  /* A handover that is alive and waiting on a run is not overdue, however
     long the run's node takes - but only while the deck still answers: the
     last value seen before it went away says "alive" even if the successor
     never comes up, so an unreachable deck is judged on elapsed time alone. */
  if (reachable && upgrade.handover_alive === true) return false;
  const startedAt = Date.parse(upgrade.started_at);
  return Number.isFinite(startedAt) && Date.now() - startedAt > UPGRADE_WAIT_LIMIT_MS;
}

/* The headline for a busy upgrade stage. Kept short: the sentence that
   actually says what is happening is `upgrade.waiting_on` or
   `upgradeStageDetail`, next to it. */
function upgradeStageLabel(stage) {
  switch (stage) {
    case "downloading": return "Replacing the binary.";
    case "replaced": return "Binary replaced.";
    case "parking": return "Finishing the legacy upgrade migration.";
    case "restarting": return "Restarting web and scheduler.";
    default: return "Upgrading.";
  }
}

/* A generic sentence for a busy stage, used when the server has nothing more
   specific to say - `upgrade.waiting_on` is preferred when it is set, which
   is only while `parking` names a run it is actually waiting on. */
function upgradeStageDetail(stage) {
  switch (stage) {
    case "downloading": return "Fetching and installing the new binary. This takes a few seconds.";
    case "replaced": return "About to hand the address to the successor.";
    case "parking": return "The previous embedded scheduler is finishing its migration.";
    case "restarting": return "Task and chat workers continue on their started executable. This page reconnects on its own.";
    default: return "";
  }
}

/* The strip is one slim line: the explanatory sentence (#loop-why) is written
   by many places, so rather than patch each one a single observer mirrors it
   into a tooltip and into the one (i) panel (#loop-detail, with the version
   details). A failure, an upgrade note or a pending stop confirmation shows
   the sentence inline instead (see app.css), so the panel does not repeat it. */
function initLoopDetail() {
  const why = $("loop-why");
  const box = $("daemon");
  if (!why || !box) return;
  const sync = () => {
    const note = why.hidden ? "" : (why.textContent || "").trim();
    setAttr(box.querySelector(".daemon-body"), "title", note || null);
    syncLoopInfo();
  };
  new MutationObserver(sync).observe(why, { childList: true, characterData: true, subtree: true, attributes: true, attributeFilter: ["hidden"] });
  /* The forced-inline states change the panel's content too. */
  new MutationObserver(syncLoopInfo).observe(box, { subtree: true, attributes: true, attributeFilter: ["data-state", "data-upgrade-failed", "data-armed"] });
  /* The status sentence can carry an error or a stuck-handover message that
     the ellipsis cuts: keep it readable as a tooltip too. */
  const text = box.querySelector(".daemon-text");
  const syncText = () => setAttr(text, "title", (text.textContent || "").trim() || null);
  new MutationObserver(syncText).observe(text, { childList: true, characterData: true, subtree: true });
  syncText();
  const info = $("loop-info");
  if (info) info.onclick = () => {
    loopInfoOpen = !loopInfoOpen;
    syncLoopInfo();
  };
  sync();
}

// The open intent is a click-only flag: health polling and reconnects never
// reset it, and an empty panel merely hides while the flag is kept.
let loopInfoOpen = false;
let loopVersionText = "";
let loopWebVersionText = "";
let loopVersionsDiffer = false;
function syncLoopInfo() {
  const box = $("daemon");
  const why = $("loop-why");
  const info = $("loop-info");
  if (!box || !why || !info) return;
  const armed = Boolean(box.querySelector('[data-armed="yes"]'));
  const inline = armed || box.dataset.state === "failed" || box.dataset.upgradeFailed === "yes";
  const note = why.hidden || inline ? "" : (why.textContent || "").trim();
  const hasContent = Boolean(note) || Boolean(loopVersionText);
  const open = loopInfoOpen && hasContent;
  setText($("loop-detail-why"), note);
  show($("loop-detail-why"), Boolean(note));
  setText($("loop-web-version"), loopWebVersionText);
  show($("loop-web-version"), Boolean(loopWebVersionText));
  setText($("loop-detail-version"), loopVersionText);
  show($("loop-detail-version"), Boolean(loopVersionText));
  setAttr(info, "data-mismatch", loopVersionsDiffer && loopVersionText ? "yes" : null);
  setAttr(info, "aria-expanded", String(open));
  setAttr(info, "aria-label", `${loopInfoOpen ? "Hide" : "Show"} details${loopVersionsDiffer && loopVersionText ? "; versions differ" : ""}`);
  show(info, hasContent);
  show($("loop-detail"), open);
}
initLoopDetail();
// Separate from the transient transport alert: normal polling must not erase
// an update failure before someone can read it or after the page reloads.
let upgradeSending = false;
let upgradeError = null;
const dismissedUpgradeErrors = new Set();
function renderUpgradeError() {
  const progress = state.health && state.health.upgrade;
  const busy = progress && UPGRADE_BUSY_STAGES.has(progress.stage);
  const saved = state.health && state.health.upgrade_request_error;
  const failure = upgradeError || saved || (progress && progress.stage === "failed"
    ? { error: progress.detail || "The upgrade did not complete.", to: progress.to, started_at: progress.started_at } : null);
  const key = failure ? JSON.stringify(failure) : null;
  const box = $("upgrade-error");
  if (busy) {
    upgradeError = null;
    dismissedUpgradeErrors.add(key);
  }
  const visible = !busy && failure && !dismissedUpgradeErrors.has(key);
  show(box, Boolean(visible));
  if (!visible) return;
  const target = failure.to || (state.health && state.health.update && state.health.update.to);
  const retry = Number.isFinite(failure.retry_at)
    ? ` Retry after ${new Date(failure.retry_at * 1000).toLocaleString()}.`
    : Number.isFinite(failure.retry_after_secs) ? ` Retry after ${failure.retry_after_secs} seconds.` : "";
  setText($("upgrade-error-text"), `Could not update${target ? ` to ${target}` : ""}: ${failure.error}${retry} You can retry using the update button (confirm twice).`);
  $("upgrade-error-dismiss").onclick = () => {
    dismissedUpgradeErrors.add(key);
    show(box, false);
  };
}

function renderLoop() {
  renderUpgradeError();
  const box = $("daemon");
  const text = box.querySelector(".daemon-text");
  const why = $("loop-why");
  const button = $("loop-toggle");
  const controls = $("loop-controls");
  const quiet = (note) => {
    setText(why, note);
    show(why, Boolean(note));
    show(button, false);
    button.dataset.armed = "";
    button.onclick = null;
    syncControls();
  };

  const park = $("loop-park");
  show(park, false);
  park.disabled = false;
  const upgradeBtn = $("loop-upgrade");
  show(upgradeBtn, false);

  /* The build answering, straight from /api/health - which is the only place
     that knows it, and until now the only place it could be read at all: an
     operator who tapped Update & restart had to curl the server to find out
     whether the new binary came back. Hidden rather than guessed while the
     first health tick is outstanding. */
  const version = state.health && typeof state.health.version === "string"
    ? state.health.version.trim()
    : "";
  const jobs = Array.isArray(state.health && state.health.jobs) ? state.health.jobs : [];
  const executionJobs = jobs.filter((job) => job.kind !== "scheduler");
  const taskJobs = executionJobs.filter((job) => job.kind === "task" && job.queue_owned === true);
  const scheduler = jobs.find((job) => job.kind === "scheduler");
  const workerVersions = [...new Set(executionJobs.map((job) => job.version ? `v${job.version}` : "starting"))].join(", ");
  const workerSummary = executionJobs.length ? ` \u00b7 ${plural(executionJobs.length, "worker", "workers")} (${workerVersions})` : "";
  const schedulerSummary = scheduler ? ` \u00b7 serve ${scheduler.version ? `v${scheduler.version}` : "starting"}` : "";
  const detail = version
    ? [`web v${version}${schedulerSummary}${workerSummary}`, `Web ${version} serves this page.`, ...jobs.map((job) => `${job.kind} ${job.key}: ${job.version ? `v${job.version}` : "starting"} / ${job.generation} (pid ${job.pid || "starting"})`)].join("\n")
    : "";
  const knownVersions = [version, ...jobs.map((job) => job.version)]
    .filter((value) => typeof value === "string")
    .map((value) => value.trim().replace(/^v/, ""))
    .filter((value) => value && value !== "starting");
  const mismatch = new Set(knownVersions).size > 1;
  const versionAvailable = Boolean(version) && !state.healthError;
  loopVersionText = versionAvailable ? detail : "";
  loopWebVersionText = versionAvailable ? `v${version.replace(/^v/, "")}` : "";
  loopVersionsDiffer = mismatch;

  /* The info button and every button live in one grid cell (.daemon-controls) so
     that hiding or showing any one of them never changes how many items the
     .daemon grid itself is laying out. Called from every place below that
     touches one of their `hidden` flags, so the wrapper's own visibility
     always tracks whether it actually has anything in it. */
  const syncControls = () => {
    syncLoopInfo();
    show(controls, !$("loop-info").hidden || !button.hidden || !park.hidden || !upgradeBtn.hidden);
  };
  syncControls();

  /* `question` is set only for a stop, which is confirmed by a second tap. A
     redraw while that tap is pending keeps showing the question, so the
     label never reads "Stop the loop" while the next tap already commits. */
  const control = (kind, label, note, question = null) => {
    setText(why, note);
    show(why, true);
    setAttr(button, "data-kind", kind);
    if (question && button.dataset.armed === "yes") {
      setText(button, question);
    } else {
      button.dataset.armed = "";
      setText(button, label);
    }
    show(button, true);
    button.disabled = false;
    button.onclick = () => {
      if (question && !confirmed(button, question)) return;
      setLoop(kind === "start");
    };
    syncControls();
  };

  /* Explicit park remains available for active task workers even when the
     scheduler has stopped; it is never an update prerequisite. */
  const parkControl = (label, note) => {
    setText(park, label);
    setAttr(park, "title", note);
    show(park, true);
    park.onclick = () => setLoop(false, true);
    syncControls();
  };

  if (state.healthError) {
    setAttr(box, "data-state", "failed");
    setAttr(box, "data-owned", null);
    setText(text, "Scheduler and worker state unavailable.");
    quiet(state.healthError);
    return;
  }

  if (!state.health) {
    setAttr(box, "data-state", null);
    setAttr(box, "data-owned", null);
    setText(text, "Connecting\u2026");
    quiet(null);
    return;
  }

  /* An upgrade this deck set in motion, ahead of every other loop state:
     while the binary is being replaced or the deck is waiting to hand the
     address over, that is the one fact on screen worth reporting, and the
     states below either do not apply yet (the successor has not started, so
     `loop`/`daemon` here are still this process's own) or say nothing about
     why the deck went quiet. */
  /* Named `upgradeInfo` rather than `upgrade`: this scope also has to say
     `upgradeBtn.onclick = upgrade` further down, naming the function that
     posts `/api/upgrade` - a `const upgrade` here would shadow it for the
     rest of this function and silently turn that click handler into data. */
  const upgradeInfo = state.health.upgrade || null;
  const upgradeStage = upgradeInfo ? upgradeInfo.stage : null;

  if (upgradeStage && UPGRADE_BUSY_STAGES.has(upgradeStage)) {
    const stuckSecs = Number.isFinite(upgradeInfo.stuck_for_secs) ? upgradeInfo.stuck_for_secs : null;
    const overdue = upgradeOverdue(upgradeInfo) || stuckSecs !== null;
    setAttr(box, "data-state", overdue ? "failed" : "upgrading");
    setAttr(box, "data-owned", null);
    clear(text);
    text.append(el("b", {
      text: stuckSecs !== null
        ? `Handover stuck in ${upgradeStage} for ${Math.floor(stuckSecs / 60)} min.`
        : (overdue ? "The upgrade is taking longer than expected." : upgradeStageLabel(upgradeStage)),
    }));
    const stuckHint = upgradeInfo.stuck_kind === "never_entered"
      ? "The old process may need to be restarted by hand; see upgrade.log under the magi home."
      : "See upgrade.log under the magi home.";
    quiet(stuckSecs !== null
      ? `${upgradeInfo.waiting_on || "Nothing is moving."} ${stuckHint} (Once the address is released this page cannot reach the deck, so this is the last value it saw.)`
      : overdue
      ? `Asked for ${upgradeInfo.to || "an update"} more than an hour ago and has not come back. Check on it by hand.`
      : [upgradeInfo.waiting_on || upgradeStageDetail(upgradeStage),
         upgradeStage === "restarting" ? upgradeInfo.detail : null].filter(Boolean).join(" "));
    state.lastUpgradeStage = upgradeStage;
    return;
  }

  /* Announce transitions; the dedicated error panel retains failed attempts. */
  if (upgradeStage === "done" && UPGRADE_BUSY_STAGES.has(state.lastUpgradeStage)) {
    announce(`Updated to ${upgradeInfo.to || "the new build"} \u2014 back and running.`);
  }
  if (upgradeStage === "failed" && state.lastUpgradeStage !== "failed") {
    announce(`The upgrade to ${upgradeInfo.to || "a new release"} did not complete.${upgradeInfo.detail ? ` ${upgradeInfo.detail}` : ""} The loop itself is unaffected.`);
  }
  state.lastUpgradeStage = upgradeStage;
  setAttr(box, "data-upgrade-failed", upgradeStage === "failed" ? "yes" : null);

  const loop = state.health.loop || state.loop || {};
  const daemon = loop.daemon || state.health.daemon || {};
  clear(text);

  /* `completed` is null until the loop has written a heartbeat, and "0 tasks
     done" is a different claim from "not reporting yet", so the count is
     omitted rather than guessed. */
  const done = Number(daemon.completed);
  const tail = Number.isFinite(done) ? ` \u00b7 ${plural(done, "task done", "tasks done")}` : "";
  /* A durable startup reservation reports the scheduler before its first
     heartbeat. Neither signal depends on the web generation that started it. */
  const running = Boolean(loop.running) || Boolean(daemon.running);
  /* Only legacy schedulers lack durable controls. A new detached scheduler
     remains controllable even when another web generation started it. */
  const foreign = Boolean(daemon.running) && loop.owned === false;
  setAttr(box, "data-owned", foreign ? "no" : null);

  /* Offer replacement independently of scheduler state. Legacy embedded
     schedulers need the one-time migration path; independent workers do not. */
  const update = state.health.update || { available: false, to: null };
  const canUpgrade = !foreign && (update.available || !$("upgrade-error").hidden);
  show(upgradeBtn, canUpgrade);
  if (canUpgrade && upgradeBtn.dataset.armed !== "yes") {
    setText(upgradeBtn, update.to ? `Update to ${update.to}` : "Update & restart");
    upgradeBtn.disabled = upgradeSending;
    if (upgradeSending) setText(upgradeBtn, "Upgrading\u2026");
    upgradeBtn.onclick = upgrade;
  }

  /* Stop ends scheduling promptly; execution workers remain independent.
     Park is an explicit, separate request to stop at a node boundary. */
  const asked = !foreign && state.stopAskedAt > 0 && Date.now() - state.stopAskedAt < STOP_ASK_MS;
  if (running && (loop.stopping || loop.parking || asked)) {
    setAttr(box, "data-state", "stopping");
    text.append(
      el("b", { text: loop.parking ? "Parking workers." : "Stopping the scheduler." }),
      " No new task is claimed. Active workers are not cancelled.",
    );
    quiet(`The scheduler stops independently${tail}.`);
    if (loop.parking) {
      text.append(" Task workers stop at their next node boundary.");
    } else if (taskJobs.length > 0) {
      parkControl("Park at the next step",
        "Explicitly stops task workers at their next node boundary and leaves their runs resumable. Updating does not require this.");
    }
    return;
  }

  if (!running) {
    if (taskJobs.length > 0) {
      parkControl("Park active task workers",
        "The scheduler is off, but task workers continue. Park explicitly stops them at their next node boundary.");
    }
    const waiting = runnableTasks();
    const error = typeof loop.last_error === "string" && loop.last_error.trim() ? loop.last_error : null;

    /* The loop died rather than being stopped. Kept until the next start
       clears it, and it is the only way somebody holding a phone learns the
       difference \u2014 so it is rendered as its own state, in the fault
       colour the two ordinary "off" states deliberately avoid. */
    if (error) {
      setAttr(box, "data-state", "failed");
      text.append(el("b", { text: "The loop stopped on an error." }), " ", error);
      control("start", "Start the loop again", `${waiting ? `${plural(waiting, "task", "tasks")} still waiting. ` : ""}Starting it clears this error. ${startCost(loop)}`);
      return;
    }

    if (waiting) {
      /* The state this strip exists for. Gold, not rust: the loop being off
         is not a fault, it is a tap away \u2014 and a fault colour here taught
         the operator to ignore the one band that needed them. */
      setAttr(box, "data-state", "waiting");
      text.append(
        el("b", { text: `${plural(waiting, "task", "tasks")} waiting.` }),
        " The loop is off, so nothing will be claimed until you start it.",
      );
      control("start", "Start the loop", startCost(loop));
      return;
    }
    setAttr(box, "data-state", "off");
    text.append(
      el("b", { text: "Loop is off." }),
      executionJobs.length
        ? ` ${plural(executionJobs.length, "execution worker continues", "execution workers continue")} independently.`
        : waiting === null ? " Nothing has been claimed." : " Nothing is queued, so nothing is waiting.",
    );
    control("start", "Start the loop", `${startCost(loop)} Until one is filed it just watches the queue.`);
    return;
  }

  if (daemon.current && daemon.current.length > 0) {
    setAttr(box, "data-state", "working");
    const first = daemon.current[0];
    const rest = daemon.current.length - 1;
    text.append(
      el("b", { text: "Working" }),
      " on ",
      currentRunLink(daemon),
      first.task
        ? el("span", { class: "daemon-run", text: ` \u2190 task ${shortId(first.task)}` })
        : null,
      rest > 0 ? ` (and ${plural(rest, "other run", "other runs")})` : null,
      tail,
    );
  } else if (daemon.idle) {
    setAttr(box, "data-state", "idle");
    text.append(el("b", { text: "Loop idle." }), ` ${daemonIdleWording(daemon.dispatch_wait, runnableTasks())}${tail}.`);
  } else if (daemon.running) {
    setAttr(box, "data-state", "working");
    text.append(el("b", { text: "Working." }), ` Claiming a task${tail}.`);
  } else {
    /* Started here, no heartbeat on disk yet. Said as its own sentence rather
       than borrowed from `idle`, because "nothing runnable in the queue" would
       be a claim about the queue that nothing has checked. */
    setAttr(box, "data-state", "working");
    text.append(el("b", { text: "Started." }), " Waiting for the loop\u2019s first heartbeat.");
  }

  /* Someone started the loop in another process. Both endpoints answer 409
     for a loop this one does not own, so no button is offered: a control that
     silently fails is worse than none. The queue is being drained either way,
     which is the part the operator actually needs to know. */
  if (foreign) {
    const pid = Number(daemon.pid);
    quiet(`${Number.isFinite(pid) && pid ? `Process ${pid} owns` : "Another process owns"} this loop, so this page can watch it but not stop it. The queue is being drained regardless \u2014 nothing is waiting on you.`);
    return;
  }

  if (taskJobs.length > 0) {
    parkControl("Park at the next step",
      "Explicitly stops task workers at their next node boundary and leaves runs resumable. Updating never requires parking.");
  }
  control("stop", "Stop the scheduler",
    "Stops claiming new tasks promptly. Active task and chat workers continue independently.",
    "Stop claiming new tasks? Active workers will continue.");
}

/* Replace the installed binary, then restart web and scheduler. Execution
   workers stay alive on their original executable; no node or chat wait is
   part of this handover. The phone reconnects after the 202 acknowledgement. */
/* The upgrade's own line survives change-stream redraws during replacement. */
function quietNote(text) {
  const why = $("loop-why");
  if (!why) return;
  setText(why, text);
  show(why, Boolean(text));
}

async function upgrade() {
  if (upgradeSending) return;
  const btn = $("loop-upgrade");
  if (!confirmed(btn, "Replace the binary and restart?")) return;
  upgradeSending = true;
  const target = state.health && state.health.update && state.health.update.to;
  // Snapshot failure identities before the POST: health may report this
  // attempt failing before its acknowledgement reaches the browser.
  const priorFailures = [];
  const health = state.health || {};
  if (health.upgrade_request_error) priorFailures.push(JSON.stringify(health.upgrade_request_error));
  if (health.upgrade && health.upgrade.stage === "failed") {
    priorFailures.push(JSON.stringify({ error: health.upgrade.detail || "The upgrade did not complete.", to: health.upgrade.to, started_at: health.upgrade.started_at }));
  }
  btn.disabled = true;
  setText(btn, "Upgrading\u2026");
  try {
    const out = await postJson(API.upgrade);
    upgradeError = null;
    for (const failure of priorFailures) dismissedUpgradeErrors.add(failure);
    renderUpgradeError();
    ok();
    const detail = out.detail || "The deck is replacing itself and will come back.";
    announce(detail);
    /* Nothing newer to install: say so and give the button back, rather than
       leaving "Upgrading…" on a deck that did not move. */
    if (!out.to) {
      setText(btn, "Update & restart");
      btn.disabled = false;
      quietNote(detail);
      return;
    }
    setText(btn, "Restarting web and scheduler\u2026");
    quietNote(detail);
  } catch (error) {
    setText(btn, "Update & restart");
    btn.disabled = false;
    const progress = state.health && state.health.upgrade;
    if (!progress || !UPGRADE_BUSY_STAGES.has(progress.stage)) {
      upgradeError = { error: error.message, to: target, retry_at: error.retry_at, retry_after_secs: error.retry_after_secs };
      dismissedUpgradeErrors.clear();
      renderUpgradeError();
    }
  } finally {
    upgradeSending = false;
    btn.disabled = false;
  }
}

/* One tap arms, the second commits, and the label says which state it is in.
   Used for the upgrade because it ends the process the operator is talking
   to - and a mis-tap that restarts the deck mid-competition is the kind of
   thing a phone in a pocket does. Also used to stop the loop. The label is
   saved once, when arming, and put back on timeout. */
function confirmed(btn, question) {
  if (btn.dataset.armed === "yes") {
    btn.dataset.armed = "";
    return true;
  }
  const label = btn.textContent;
  btn.dataset.armed = "yes";
  setText(btn, question);
  setTimeout(() => {
    if (btn.dataset.armed === "yes") {
      btn.dataset.armed = "";
      setText(btn, label);
    }
  }, 6000);
  return false;
}

async function setLoop(running, park = false) {
  const button = $("loop-toggle");
  const parkBtn = $("loop-park");
  button.disabled = true;
  if (park) {
    parkBtn.disabled = true;
    setText(parkBtn, "Parking\u2026");
  } else {
    setText(button, running ? "Starting\u2026" : "Stopping\u2026");
  }
  try {
    const view = await withPending([park ? parkBtn : button], () => postJson(API.loop, { running, park }));
    /* Set before applyLoop, so the render that follows already knows this
       page asked \u2014 that is what puts an idle loop into `stopping`. */
    state.stopAskedAt = running ? 0 : Date.now();
    applyLoop(view);
    ok();
    announce(running
      ? "Loop started. It claims the highest-priority task next."
      : view.stopping
        ? "Loop asked to stop. It finishes the run it is on first."
        : "Loop asked to stop. It goes quiet within a few seconds.");
  } catch (error) {
    /* 409 is not a failure of this page: the loop is already running, or it
       belongs to another process. The server's own message names which, and
       the pid when there is one, so it is shown verbatim. */
    fail(error.status === 409
      ? `The loop did not change: ${error.message}`
      : `Could not ${running ? "start" : "stop"} the loop: ${error.message}`);
    await loadLoop();
  } finally {
    button.dataset.armed = "";
    renderLoop();   /* restores the label, whichever way it went */
  }
}

/* One place where a LoopView lands, so /api/loop and the `loop` block inside
   /api/health cannot disagree about what is on screen. Also where a stop this
   page asked for is finally confirmed: the loop going quiet is the event, and
   it arrives on a later view rather than in the answer to the request. */
function applyLoop(view) {
  const stopped = state.stopAskedAt > 0 && view && !view.running && !view.stopping;
  state.loop = view;
  if (state.health) state.health.loop = view;
  if (stopped) {
    state.stopAskedAt = 0;
    announce("Loop stopped.");
  }
  renderLoop();
}

async function loadLoop({ background = false } = {}) {
  try {
    applyLoop(await getJson(API.loop));
    resetUnreachable();
    clearUnreachableBanner();
  } catch (error) {
    failFor(background, `Could not read the loop: ${error.message}`, error);
  }
}

/* ---- runs list --------------------------------------------------------- */
function createRunCard() {
  const chipSlot = el("span", { class: "run-chip" });
  const whenSlot = el("time", { class: "card-when" });
  const title = el("h2", { class: "card-title" });
  const runId = el("span", { class: "repo run-id" });
  const repo = el("span", { class: "repo" });
  const counts = el("span");
  const winner = el("span", { class: "win" });
  const reviews = el("span");
  const meta = el("div", { class: "card-meta" }, runId, repo, counts, winner, reviews);
  const note = el("p", { class: "card-note" });
  /* Two attempts at one task are two cards with the same title, and the deck
     used to give no hint which was which - "why are there two of the same,
     one stalled and one blocked?" was the reasonable question. The older one
     now says what replaced it. Sits with the note rather than in the chip
     row: it explains the card's standing, and a chip would read as another
     status. */
  const superseded = el("p", { class: "card-note card-superseded" });
  const event = el("p", { class: "card-event" });
  const snippet = el("p", { class: "card-snippet", hidden: true });
  const rail = el("p", { class: "run-activity-brief" });

  const card = el("a", { class: "card run-card" },
    el("div", { class: "card-top" }, chipSlot, whenSlot),
    title, meta, note, superseded, event, snippet, rail,
  );

  /* The card is one big anchor, which is the affordance the whole phone
     layout leans on, and an anchor may contain neither another anchor nor a
     button. The pull-request link and the Answer action therefore live in a
     sibling strip that CSS draws as the bottom of the same card. */
  const prLink = el("a", { class: "pr-link", target: "_blank", rel: "noopener noreferrer" });
  const checks = el("span");
  const prRound = el("span", { class: "pr-round" });
  const tailGo = el("a", { class: "btn btn-gold tail-go" });
  const tailNote = el("p", { class: "tail-note" });
  const tail = el("div", { class: "card-tail" }, prLink, checks, prRound, tailGo, tailNote);

  const row = el("li", {}, card, tail);
  row.refs = { card, chipSlot, whenSlot, title, runId, repo, counts, winner, reviews, note, superseded,
               event, snippet, rail, tail, prLink, checks, prRound, tailGo, tailNote };
  return row;
}

function updateRunCard(row, run) {
  const r = row.refs;
  /* `waiting` is a field of its own on the summary precisely because the
     status string still names the node the run parked in. It wins: a run
     nobody is working on must not read as one that is being worked on. */
  const status = displayedRunStatus(run);
  const meta = RUN_STATUS[status] || {};
  const parked = isWaiting(run);
  const tone = toneOf(status, RUN_STATUS);

  r.card.setAttribute("href", `#/runs/${run.id}`);
  setAttr(r.card, "data-run-id", run.id);
  renderSnippet(r.snippet, searchHit("runs", run.id));
  setAttr(r.card, "data-tone", tone);
  setAttr(row, "data-tone", tone);

  setChip(r.chipSlot, status, RUN_STATUS);

  const at = when(run.updated_at || run.created_at);
  setText(r.whenSlot, at.text);
  setAttr(r.whenSlot, "datetime", run.updated_at || run.created_at);
  setAttr(r.whenSlot, "title", `updated ${at.title}`);

  setText(r.title, run.title || run.instruction || run.id);
  setText(r.runId, shortId(run.id));
  setAttr(r.runId, "title", run.id);
  setText(r.repo, run.repo_name || "");
  setAttr(r.repo, "title", run.repo || "");

  const cands = Number(run.candidates) || 0;
  const viable = Number(run.viable) || 0;
  const judges = Number(run.judges) || 0;
  const bits = [];
  if (cands) bits.push(viable === cands ? plural(cands, "candidate", "candidates") : `${viable}/${cands} viable`);
  if (judges) bits.push(plural(judges, "judge", "judges"));
  setText(r.counts, bits.join(", "));
  show(r.counts, bits.length > 0);

  setText(r.winner, run.winner ? `winner ${run.winner}` : "");
  show(r.winner, Boolean(run.winner));

  const rounds = Number(run.reviews) || 0;
  const losses = Number(run.quota_losses) || 0;
  const extra = [];
  if (rounds) extra.push(plural(rounds, "review round", "review rounds"));
  if (losses) extra.push(`${plural(losses, "seat", "seats")} lost to quota`);
  setText(r.reviews, extra.join(", "));
  show(r.reviews, extra.length > 0);
  separate(r.reviews.parentNode);

  /* Spell out the endings that look like results but are not. `waiting` is
     excluded because the strip below says it better, and with a button. */
  const spell = Boolean(meta.note) && status !== "merged" && status !== "ready" && status !== "waiting";
  setText(r.note, spell ? meta.note : "");
  show(r.note, spell);

  const later = typeof run.superseded_by === "string" ? run.superseded_by : null;
  setText(r.superseded, later ? `Superseded by ${later} \u2014 a later attempt at the same task.` : "");
  show(r.superseded, Boolean(later));

  /* The run's own last line, on finished runs as well as moving ones. It used
     to be hidden the moment a run stopped, which is exactly when it is worth
     most: a `stalled` card then explained itself with a generic note while
     "verdict rests on 1 of 3 judges (quorum 2)" sat unread in the record, and
     a `blocked` one offered a guess with an "or" in it instead of "no check
     status is readable on the pull request". */
  setText(r.event, run.event || "");
  show(r.event, Boolean(run.event));

  const ask = parked ? openFor(run.id)[0] : null;
  setText(r.rail, run.activity || "");
  show(r.rail, Boolean(run.activity));

  updateRunTail(row, run, { parked, ask });
}

/* The strip under the card: where the pull request lives, and where the one
   action the operator can take on a run appears when there is one. */
function updateRunTail(row, run, { parked, ask }) {
  const r = row.refs;
  const pr = run.pr && typeof run.pr === "object" ? run.pr : null;

  // The href goes through `forgeUrl`: a run record is data magi wrote, but a
  // `javascript:` value in it would be one tap from running in the operator's
  // session, and a link that cannot be trusted is not shown at all.
  const prHref = pr ? forgeUrl(pr.url) : null;
  if (prHref) {
    setAttr(r.prLink, "href", prHref);
    setAttr(r.prLink, "title", prHref);
    setText(r.prLink, `PR #${pr.number}`);
  }
  show(r.prLink, Boolean(prHref));

  if (pr) r.checks.replaceChildren(checksChip(pr));
  show(r.checks, Boolean(pr));

  const rounds = pr ? Number(pr.rounds) || 0 : 0;
  setText(r.prRound, rounds ? `land round ${Number(pr.round) || 0} of ${rounds}` : "");
  show(r.prRound, rounds > 0);

  if (ask) {
    setAttr(r.tailGo, "href", "#/questions");
    setText(r.tailGo, "Answer");
    setAttr(r.tailGo, "aria-label", `Answer: ${ask.summary || "the open question"}`);
  }
  show(r.tailGo, Boolean(ask));

  const note = parked
    ? `Waiting on you: ${(ask && ask.summary) || "an agent asked for a decision."}`
    : run.waiting
      ? "Answered. The loop picks this up on its next tick."
      : pr
        ? landNote(pr)
        : "";
  setText(r.tailNote, note);
  show(r.tailNote, note !== "");

  const tailed = Boolean(pr) || Boolean(run.waiting);
  show(r.tail, tailed);
  setAttr(row, "data-tail", tailed ? "1" : null);
}

/* ---- runs: grouping into sections ------------------------------------- *
 * The plain, updated-first list stops being readable once a few dozen runs
 * pile up, so it is split into the four questions an operator actually asks:
 * is anything waiting on me, what's moving, what landed, and what didn't.
 * `waiting` (the field, not the refined isWaiting() the card tail uses) wins
 * over status here on purpose \u2014 a run parked on a question is the one
 * thing that needs a human regardless of which node it stopped in. */
const RUN_SECTIONS = [
  { key: "waiting", label: "Waiting on you", defaultOpen: true },
  { key: "stale", label: "Needs attention", defaultOpen: true },
  { key: "flight", label: "In flight", defaultOpen: true },
  { key: "landed", label: "Landed", defaultOpen: true },
  { key: "ended", label: "Ended", defaultOpen: true },
];

/* `live` is the server's process-identity check, not an age heuristic. A
   legacy run with no recorded driver is `unknown`, deliberately not stale:
   guessing would turn a still-running manual invocation into a false alarm. */
function isStale(run) {
  if (run.display_status) return run.display_status === "stale";
  const status = String(run.status || "");
  return run.live === "dead" && !run.waiting
    && !["merged", "ready", "stalled", "blocked", "failed", "verified_noop", "superseded", "already_in_base"].includes(status);
}

/* A run that has not finished is never "an old attempt", whatever its
   `superseded_by` says: hiding it would drop a live card while the state
   chip's count still includes it. Only a `done` run may be hidden or folded
   as superseded. */
function isLiveAttempt(run) {
  return !run.done;
}

function displayedRunStatus(run) {
  /* The server's verdict that a later attempt replaced a run nobody drives
     any more: it wins over everything, `waiting` included. */
  if (run.badge_status === "superseded" || run.badge_status === "stale") return run.badge_status;
  if (run.waiting) return "waiting";
  if (run.unmerged_by_design) return "unmerged";
  if (run.display_status) return run.display_status;
  return isStale(run) ? "stale" : String(run.status || "");
}

function runSection(run) {
  if (run.waiting) return "waiting";
  if (isStale(run)) return "stale";
  // `unmerged_by_design` is still `status: "ready"` on the wire, but nothing
  // ever lands it, so grouping it under "Landed" would say the opposite of
  // what happened; it belongs with the other runs that stopped for good.
  if (run.unmerged_by_design) return "ended";
  const status = String(run.status || "");
  if (status === "merged" || status === "ready") return "landed";
  if (status === "stalled" || status === "blocked" || status === "failed" || status === "verified_noop" || status === "superseded" || status === "already_in_base") return "ended";
  return "flight";
}

/* ---- runs: state chips -------------------------------------------------- *
 * A second, independent lens on the same heads RUN_SECTIONS groups. The tree
 * The toolbar's scope select narrows by section/repo; these chips narrow by
 * state. Both render everywhere, a phone included.
 *
 * Defaulting to "active" (in flight + waiting) rather than "all" is the
 * point: a finished run needs nobody's attention, and piling every merged,
 * failed and superseded run above the handful still moving is exactly the
 * "too much to read on a phone" complaint this exists to fix. "done" and
 * "all" stay one tap away for whoever wants the history. */
const RUN_STATE_FILTERS = [
  { key: "active", label: "Active", countNoun: "active", match: (run) => !run.done },
  { key: "flight", label: "In flight", countNoun: "in flight", match: (run) => !run.done && !run.waiting && !isStale(run) },
  { key: "stale", label: "Needs attention", countNoun: "stale", match: isStale },
  { key: "waiting", label: "Waiting", countNoun: "waiting", match: (run) => Boolean(run.waiting) },
  { key: "done", label: "Done", countNoun: "done", match: (run) => Boolean(run.done) },
  { key: "all", label: "All", countNoun: "runs", match: () => true },
];

function activeRunStateFilter() {
  return RUN_STATE_FILTERS.find((f) => f.key === state.runsStateFilter) || RUN_STATE_FILTERS[0];
}

function matchesRunState(run) {
  return activeRunStateFilter().match(run);
}

/* runSection() and RUN_STATE_FILTERS read two different fields of a run
   (status/waiting vs. done/waiting) and are picked independently — the scope
   select and the chips — but renderRuns() ANDs them together.
   Some pairings can never both be true for any run: every "landed"/"ended"
   run is done by construction, so pairing either with "Active" or "In
   flight" always yields zero cards, and "flight" (not done, not waiting)
   can never meet the "waiting" tree section. Checked against a handful of
   representative (waiting, status) shapes rather than a hand-written table,
   so a future field added to either side can't silently drift out of sync
   with this check.
   `waiting: true` does not imply `done: false`: `RunStatus::resumable()`
   (mirrored by `ask::Questions::settle_run` on the Rust side) only abandons
   a run's open question once it lands on Merged, Ready or Failed — Stalled
   and Blocked are both "done" (`RunStatus::done()`) yet stay resumable, so
   a run parked there keeps its open question and still reads `waiting:
   true`. Those two are the only done statuses a waiting run can carry;
   Merged/Ready/Failed/VerifiedNoop always have their question swept before
   that status is ever saved. */
const REPRESENTATIVE_RUN_SHAPES = [
  { waiting: true, status: "implementing" },
  { waiting: true, status: "stalled" },
  { waiting: true, status: "blocked" },
  { waiting: false, status: "implementing" },
  { waiting: false, status: "implementing", live: "dead" },
  { waiting: false, status: "implementing", live: "dead", display_status: "parked" },
  { waiting: false, status: "merged" },
  { waiting: false, status: "ready" },
  { waiting: false, status: "stalled" },
  { waiting: false, status: "blocked" },
  { waiting: false, status: "failed" },
  { waiting: false, status: "verified_noop" },
  { waiting: false, status: "superseded" },
  { waiting: false, status: "already_in_base" },
].map((shape) => ({ ...shape, done: !["implementing"].includes(shape.status) }));

function sectionCompatibleWithStateFilter(sectionKey, filterKey) {
  const filter = RUN_STATE_FILTERS.find((f) => f.key === filterKey);
  if (!filter) return true;
  return REPRESENTATIVE_RUN_SHAPES.some((run) => runSection(run) === sectionKey && filter.match(run));
}

/* Same idea as sectionCompatibleWithStateFilter, for the exact-status lens a
   stats tile can set (see openRunsFiltered): "Merged" is done by
   construction, so pairing it with "Active" or "In flight" always yields
   zero cards the same way "Landed" does. */
/* A stats bucket is not always one RunStatus: "In flight" is every active
   status and "Superseded" also takes already_in_base (mirroring src/stats.rs).
   A filter that is not a bucket key is an exact status. */
function statusInBucket(runStatus, filterStatus) {
  const bucket = STATS_VERDICT_BUCKETS.find((b) => b.key === filterStatus);
  return bucket ? bucket.statuses.includes(runStatus) : runStatus === filterStatus;
}

function statusCompatibleWithStateFilter(status, filterKey) {
  const filter = RUN_STATE_FILTERS.find((f) => f.key === filterKey);
  if (!filter) return true;
  return REPRESENTATIVE_RUN_SHAPES.some((run) => statusInBucket(run.status, status) && filter.match(run));
}

/* A head that still names a `superseded_by` (see foldRuns below) is one
   whose successor fell outside the page /api/runs returned, so it could not
   be folded under a newer card — it is genuinely an old attempt, just one
   this client has nowhere to nest. Hiding it by default is the same
   judgement call as hiding "done": it is not what an operator scanning for
   what needs them wants in front of them, and "all" still shows it. A run
   that is still live is never treated this way (see isLiveAttempt). */
function isOrphanSuperseded(run) {
  if (isLiveAttempt(run)) return false;
  return typeof run.superseded_by === "string" && run.superseded_by !== "";
}

/* Every filter a row must pass to be listed: the state chip, the old-attempt
   hiding that "all" lifts, and the section / repo / status filter. Shared by
   the loaded rows and by search hits outside the loaded window. */
function passesRunFilters(run) {
  return matchesRunState(run)
    && (state.runsStateFilter === "all" || !isOrphanSuperseded(run))
    && matchesFilter(run);
}

/* Exactly one chip is ever selected, so picking the already-selected one is
   a no-op rather than clearing back to nothing — unlike the tree filter
   above, there is no "no filter" state here for the default to fall back to. */
function selectRunStateFilter(key) {
  if (state.runsStateFilter === key) return;
  state.runsStateFilter = key;
  /* A tree section chosen earlier can be incompatible with the newly picked
     chip (e.g. tree on "Landed", chip switched to "In flight") — see
     sectionCompatibleWithStateFilter. Left alone that pair always shows zero
     cards with no way to tell why, so the now-stale tree pick is dropped
     rather than fought over. */
  if (state.runsFilter.section && !sectionCompatibleWithStateFilter(state.runsFilter.section, key)) {
    state.runsFilter = { ...state.runsFilter, section: null, repo: null };
  }
  /* Same guard for the exact-status lens a stats tile may have set (see
     openRunsFiltered and statusCompatibleWithStateFilter) — e.g. "Merged"
     (done by construction) paired with "Active" (not done) can never show a
     card either. */
  if (state.runsFilter.status && !statusCompatibleWithStateFilter(state.runsFilter.status, key)) {
    state.runsFilter = { ...state.runsFilter, status: null };
  }
  renderRuns();
}

/* Built once and then only updated in place, not rebuilt like the tree —
   there are only five of these, but a full rebuild on every SSE tick would
   still steal keyboard focus off whichever chip the operator just tapped. */
function renderRunStateChips(runs) {
  syncStateChips($("runs-state-chips"), RUN_STATE_FILTERS, state.runsStateFilter, runs, selectRunStateFilter);
}

/* Shared by Runs and Backlog: the state segmented control. Built once and
   then updated in place (count + aria-checked), so a live refresh never
   steals focus off the chip the operator just tapped. Counts come from the
   full, unfiltered `items` list. */
function syncStateChips(bar, defs, selectedKey, items, onSelect) {
  if (!bar.childElementCount) {
    for (const def of defs) {
      bar.append(el("button", {
        class: "state-chip",
        type: "button",
        role: "radio",
        "data-key": def.key,
        onclick: () => onSelect(def.key),
      },
        el("span", { class: "state-chip-label", text: def.label }),
        el("span", { class: "state-chip-count" }),
      ));
    }
  }
  for (const node of bar.children) {
    const def = defs.find((f) => f.key === node.dataset.key);
    setText(node.querySelector(".state-chip-count"), String(items.filter(def.match).length));
    setAttr(node, "aria-checked", selectedKey === def.key ? "true" : "false");
  }
}

/* Which older attempts fold into which card. `superseded_by` names the
   *successor*'s short id, so a chain is walked forward from an attempt to
   whatever replaced it until nothing newer is known. The run that walk ends
   on is the one shown; everything behind it folds under that card.

   Walking stops the moment a `superseded_by` names a short id this page has
   never heard of \u2014 cut off by `limit`, or unreadable \u2014 and the run
   in hand is shown as-is rather than assumed superseded by something it
   cannot point at. That is what keeps a run from disappearing when the
   response happens to omit the attempt that replaced it.

   It also has to stop on a cycle \u2014 two runs naming each other, however that
   record came to be \u2014 without losing either one. Walking one run at a time
   with only its own path in hand would resolve A to B and B to A: neither
   satisfies "this run is its own head", so neither ever reaches `heads`
   below and the pair vanishes silently. Each walk here instead remembers
   its whole path and, on closing a loop, mints the run the loop closed on as
   the head for every run on that path \u2014 itself included \u2014 so a cycle always
   resolves to one real, present run rather than to none. */
function foldRuns(runs) {
  const byShort = new Map();
  for (const run of runs) if (run.short) byShort.set(run.short, run);
  // A live run is always its own head: it is still going, not folded away.
  const nextOf = (run) => (!isLiveAttempt(run) && run.superseded_by && byShort.get(run.superseded_by)) || null;

  const headOf = new Map();
  for (const run of runs) {
    if (headOf.has(run.id)) continue;
    const path = [];
    const atIndex = new Map();
    let cur = run;
    while (!headOf.has(cur.id) && !atIndex.has(cur.id)) {
      atIndex.set(cur.id, path.length);
      path.push(cur);
      const next = nextOf(cur);
      if (!next) break;
      cur = next;
    }
    const head = headOf.get(cur.id) || cur;
    for (const node of path) headOf.set(node.id, head);
  }

  const heads = [];
  const childrenOf = new Map();
  for (const run of runs) {
    const head = headOf.get(run.id);
    if (head.id === run.id) {
      heads.push(run);
    } else {
      if (!childrenOf.has(head.id)) childrenOf.set(head.id, []);
      childrenOf.get(head.id).push(run);
    }
  }
  return { heads, childrenOf };
}

/* Section order preserved from RUN_SECTIONS; run order within a section
   preserved from the order `heads` arrived in, which is /api/runs' own
   updated-first order. */
function groupBySection(heads) {
  const bySection = new Map(RUN_SECTIONS.map((s) => [s.key, []]));
  for (const run of heads) bySection.get(runSection(run)).push(run);
  return bySection;
}

const repoLabel = (run) => run.repo_name || run.repo || "Unknown repository";

/* The wide-screen tree: section, then repo, each carrying the count of cards
   \u2014 cards, not raw runs, so this number always means the same thing as
   the section heading it rolls up to. Built from the *unfiltered* heads, so
   picking a node never shrinks the tree out from under the tap that picked
   it. Sections and repos with nothing in them are left out rather than shown
   at zero: an empty branch is not something to file into. */
function buildRunsTree(bySection) {
  return buildScopeSections(bySection, RUN_SECTIONS, repoLabel);
}

function buildScopeSections(bySection, definitions, repositoryLabel) {
  const sections = [];
  for (const { key, label } of definitions) {
    const heads = bySection.get(key);
    if (heads.length === 0) continue;
    const byRepo = new Map();
    for (const run of heads) {
      const repo = repositoryLabel(run);
      if (!byRepo.has(repo)) byRepo.set(repo, 0);
      byRepo.set(repo, byRepo.get(repo) + 1);
    }
    const repos = [...byRepo.entries()]
      .sort((a, b) => a[0].localeCompare(b[0]))
      .map(([repo, count]) => ({ repo, count }));
    sections.push({ key, label, count: heads.length, repos });
  }
  return sections;
}

/* Two independent lenses ANDed together: a section (\u00b1 repo) from the
   tree, and an exact status from a stats tile (see openRunsFiltered).
   Picking either through its own UI (selectRunsFilter, openRunsFiltered)
   replaces the whole state.runsFilter rather than merging into it, so the
   two never end up disagreeing with no way for the operator to tell why.
   There is no URL for any of this \u2014 it is a lens on the list already on
   screen, not a place worth deep-linking to. */
function matchesFilter(run) {
  const { section, repo, status } = state.runsFilter;
  if (status && !statusInBucket(String(run.status || ""), status)) return false;
  if (!section) return true;
  if (runSection(run) !== section) return false;
  return !repo || repoLabel(run) === repo;
}

function selectRunsFilter(section, repo, force) {
  const same = !force && state.runsFilter.section === section && state.runsFilter.repo === (repo || null)
    && !state.runsFilter.status;
  state.runsFilter = same
    ? { section: null, repo: null, status: null }
    : { section, repo: repo || null, status: null };
  /* Mirrors the guard in selectRunStateFilter: a chip picked earlier (e.g.
     "Active") can be incompatible with the newly picked section (e.g.
     "Landed", which is done by construction). Left alone that combination
     always renders "No runs match this filter." with the tree/chip state
     giving no hint that the chip is why — so land on "All", the one chip
     compatible with every section, instead. */
  if (!same && !sectionCompatibleWithStateFilter(section, state.runsStateFilter)) {
    state.runsStateFilter = "all";
  }
  renderRuns();
}

/* Stats-tile navigation into the Runs view: sets the exact-status lens and
   drops section/repo (the two are never combined - see matchesFilter's own
   comment) and always resets the state chip to "all", since a tile counts
   every run in that status regardless of whether it is currently in flight,
   waiting, or done, and the chip would otherwise silently hide the very
   runs the tile promised to show.

   applyRoute() only flips which view is visible - it does not itself
   re-render the Runs list (that only happens from loadRuns()/the SSE poll,
   since ordinarily nothing about the already-rendered cards has changed by
   the time a plain #runs navigation lands). Here state.runsFilter *has*
   just changed, so applyRoute() alone would leave last render's cards on
   screen until the next poll. applyRoute() is still called explicitly
   (rather than left to the hashchange listener) so the view flips
   synchronously even when the hash string itself doesn't change - e.g.
   tapping a tile while the Runs view happens to already be open, which
   fires no hashchange event at all - and renderRuns() is what actually
   redraws the list either way. */
function openRunsFiltered(status) {
  state.runsStateFilter = "all";
  state.runsFilter = { section: null, repo: null, status };
  location.hash = "#runs";
  applyRoute();
  renderRuns();
}

function clearRunsFilter() {
  state.runsFilter = { section: null, repo: null, status: null };
  renderRuns();
}

/* The scope control: one native <select>, a group per section with the
   section itself first and its repositories under it. Rebuilt only when its
   options change, so a live refresh never closes an open picker or moves
   focus; the selection is then derived from state.runsFilter every time. */
function renderRunsScope(sections) {
  syncScopeSelect($("runs-scope-wrap"), $("runs-scope"), sections, state.runsFilter);
}

/* Shared by Runs and Backlog. `sections` is [{ key, label, count, repos:
   [{ repo, count }] }]; `current` is { section, repo }. Option values are
   JSON [section, repo|null] (see parseScopeValue). The select is rebuilt only
   when its options change (signature), so an open picker survives live
   refreshes. */
function syncScopeSelect(wrap, select, sections, current) {
  show(wrap, sections.length > 0);
  if (sections.length === 0) {
    clear(select);
    delete select.dataset.signature;
    return;
  }
  const options = [["", "All sections and repositories"]];
  const groups = [];
  for (const section of sections) {
    const items = [[JSON.stringify([section.key, null]), `${section.label} (${section.count})`]];
    for (const r of section.repos) {
      items.push([JSON.stringify([section.key, r.repo]), `\u2003${r.repo} (${r.count})`]);
    }
    groups.push({ label: section.label, items });
  }
  const signature = JSON.stringify([options, groups]);
  if (select.dataset.signature !== signature) {
    select.dataset.signature = signature;
    clear(select);
    select.append(el("option", { value: "", text: options[0][1] }));
    for (const group of groups) {
      select.append(el("optgroup", { label: group.label },
        ...group.items.map(([value, text]) => el("option", { value, text }))));
    }
  }
  const { section, repo } = current;
  const want = section ? JSON.stringify([section, repo || null]) : "";
  if (select.value !== want) select.value = want;
  setAttr(select, "data-active", want ? "1" : null);
}

function parseScopeValue(value) {
  return value ? JSON.parse(value) : [null, null];
}

function clearRunsScope() {
  state.runsFilter = { ...state.runsFilter, section: null, repo: null };
  renderRuns();
}

/* The section / repository scope is shown by the select itself; this line
   only exists for the exact-status lens a stats tile sets, which nothing else
   on the toolbar would name. */
function renderRunsFilterBar() {
  const bar = $("runs-filter");
  const { status } = state.runsFilter;
  if (!status) {
    show(bar, false);
    return;
  }
  // STATS_VERDICT_BUCKETS is declared further down the file, but this only
  // ever runs from a render call, by which point the whole module has
  // already been evaluated once.
  const bucket = STATS_VERDICT_BUCKETS.find((b) => b.key === status);
  setText($("runs-filter-text"), `Status: ${bucket ? bucket.label : status}`);
  show(bar, true);
}

/* ---- shared: section collapse, kept in localStorage --------------------- *
 * One mechanism, two independent users (Runs, Backlog): each keeps its own
 * storage key and its own per-section default open/closed state, since
 * neither shares section keys with the other. */
function loadCollapsed(storageKey) {
  try {
    const raw = localStorage.getItem(storageKey);
    const parsed = raw ? JSON.parse(raw) : null;
    return parsed && typeof parsed === "object" ? parsed : {};
  } catch {
    return {};   /* localStorage denied (private mode) or the value was junk */
  }
}

function saveCollapsed(storageKey, collapsed) {
  try {
    localStorage.setItem(storageKey, JSON.stringify(collapsed));
  } catch {
    /* localStorage denied in private mode; the choice just won't outlive the tab */
  }
}

/* The unreadable-runs banner is dismissible, but only for the count it was
   dismissed at: a different count means something changed and it must warn
   again. The count itself (subtitle, /api/health) is never hidden. The
   in-memory copy keeps the dismissal for the tab when localStorage is denied. */
let statsUnreadableDismissed = null;

function loadUnreadableDismissed() {
  try {
    const n = Number(localStorage.getItem(STATS_UNREADABLE_DISMISSED_KEY));
    if (Number.isInteger(n) && n > 0) return n;
  } catch {
    /* localStorage denied (private mode) */
  }
  return statsUnreadableDismissed;
}

function saveUnreadableDismissed(n) {
  statsUnreadableDismissed = n;
  try {
    if (n > 0) localStorage.setItem(STATS_UNREADABLE_DISMISSED_KEY, String(n));
    else localStorage.removeItem(STATS_UNREADABLE_DISMISSED_KEY);
  } catch {
    /* the dismissal just won't outlive the tab */
  }
}

function isSectionOpen(collapsed, key, defaultOpen) {
  const saved = collapsed[key];
  return typeof saved === "boolean" ? saved : defaultOpen;
}

/* ---- shared: one section (a native <details>, for free keyboard support) *
 * `def` is one entry of a *_SECTIONS array: { key, label, defaultOpen }. */
function createSection(def, collapsed, storageKey) {
  const count = el("span", { class: "list-section-count" });
  const summary = el("summary", { class: "list-section-head" },
    el("h2", { class: "list-section-title", text: def.label }), count);
  const list = el("ol", { class: "cards" });
  const details = el("details", {
    class: "list-section",
    open: isSectionOpen(collapsed, def.key, def.defaultOpen),
  }, summary, list);
  details.dataset.key = def.key;
  details.addEventListener("toggle", () => {
    collapsed[def.key] = details.open;
    saveCollapsed(storageKey, collapsed);
  });
  details.refs = { summary, count, list };
  return details;
}

/* Keyed reconcile across sections, the same shape as syncList() above but one
   level up: a section that empties out (everything in it superseded, or
   filtered away) is removed rather than left on screen at "0 items". */
function syncSections(root, sectionDefs, itemsByKey, createFn, updateFn) {
  const existing = new Map();
  for (const child of root.children) existing.set(child.dataset.key, child);

  let previous = null;
  for (const def of sectionDefs) {
    const items = itemsByKey.get(def.key) || [];
    if (items.length === 0) continue;
    let node = existing.get(def.key);
    if (node) existing.delete(def.key);
    else node = createFn(def);
    updateFn(node, items);
    const wanted = previous ? previous.nextSibling : root.firstChild;
    if (node !== wanted) root.insertBefore(node, wanted);
    previous = node;
  }
  for (const stale of existing.values()) stale.remove();
}

/* Keep Queue rows stable through pointer capture and priority writes. */
let queueDragging = false;
let queueSaving = false;
const rowId = (row) => row.dataset.key;
const priorityOrder = (a, b) => b.priority - a.priority || a.id.localeCompare(b.id);
function queueOrder(a, b) {
  if (a.upgrade_resume_at || b.upgrade_resume_at) {
    if (!a.upgrade_resume_at) return 1;
    if (!b.upgrade_resume_at) return -1;
    const stamp = (value) => value.replace(/(?:\.(\d+))?Z$/, (_, fraction = "") => `.${fraction.padEnd(9, "0")}Z`);
    return stamp(a.upgrade_resume_at).localeCompare(stamp(b.upgrade_resume_at)) || a.id.localeCompare(b.id);
  }
  return priorityOrder(a, b);
}

/* Pick one integer if possible; otherwise expand only the contiguous interval
   needed to fit distinct priorities between its unchanged neighbours. */
function priorityEdits(tasks, from, to) {
  const desired = [...tasks];
  const [moved] = desired.splice(from, 1);
  desired.splice(to, 0, moved);
  const prev = desired[to - 1], next = desired[to + 1];
  const low = next ? next.priority + (moved.id < next.id ? 0 : 1) : -2147483648;
  const high = prev ? prev.priority - (prev.id < moved.id ? 0 : 1) : 2147483647;
  if (low <= high) {
    const priority = Math.max(low, Math.min(high, moved.priority));
    return priority === moved.priority ? [] : [{ id: moved.id, priority }];
  }
  for (let size = 1; size <= desired.length; size += 1) {
    for (let left = Math.max(0, to - size + 1); left <= to && left + size <= desired.length; left += 1) {
      const right = left + size;
      const high = left ? desired[left - 1].priority - 1 : 2147483647;
      const low = right < desired.length ? desired[right].priority + 1 : -2147483648;
      if (high - low + 1 < size) continue;
      const start = Math.max(low + size - 1, Math.min(high, moved.priority));
      return desired.slice(left, right).map((task, i) => ({ id: task.id, priority: start - i }))
        .filter((edit) => tasks.find((t) => t.id === edit.id).priority !== edit.priority);
    }
  }
  throw new Error("No integer priority space is available.");
}

function queueMoveEdits(tasks, key, prevKey, nextKey, section) {
  const moved = tasks.find((task) => task.id === key);
  if (!moved || queueSection(moved) !== section || moved.upgrade_resume_at || section === "running") {
    throw new Error("The task is no longer movable in this section.");
  }
  const items = tasks.filter((task) => queueSection(task) === section).sort(queueOrder);
  const rest = items.filter((task) => task.id !== key);
  const prev = rest.findIndex((task) => task.id === prevKey);
  const next = rest.findIndex((task) => task.id === nextKey);
  const to = prev >= 0 ? prev + 1 : next >= 0 ? next : rest.length === 0 ? 0 : -1;
  if (to < 0 || rest[to - 1]?.upgrade_resume_at || rest[to]?.upgrade_resume_at) {
    throw new Error("The list changed; the requested position is no longer available.");
  }
  return priorityEdits(items, items.indexOf(moved), to);
}

function queueDropSlot(rows, from, index, before) {
  const anchor = rows[index];
  if (!anchor) return null;
  const at = index + (before ? 0 : 1);
  const prev = rows[at - 1], next = rows[at];
  if (at === from || prev?.hasAttribute("data-upgrade-resume") || next?.hasAttribute("data-upgrade-resume")) return null;
  return { anchor, side: before ? "before" : "after", prev, next };
}

function queueDragRows(row) {
  const rows = [...row.parentElement.children];
  const from = rows.indexOf(row);
  rows.splice(from, 1);
  return { rows, from };
}

function queueReorderNotice(message) {
  setText($("queue-reorder-status"), message);
  announce(message);
}

function queueReorderAllowed() {
  return !queueSaving && !searchText("queue");
}

async function moveQueueRow(row, prev, next) {
  if (!queueReorderAllowed()) return;
  const focusId = rowId(row);
  const section = row.closest(".list-section").dataset.key;
  queueSaving = true;
  for (const control of $("queue-sections").querySelectorAll(".reorder-handle, .btn-step")) control.disabled = true;
  try {
    // A failed read must never plan a move from cached priorities.
    const tasks = await getJson(API.queue);
    for (const edit of queueMoveEdits(tasks, focusId, prev && rowId(prev), next && rowId(next), section)) {
      await postJson(API.priority(edit.id), { priority: edit.priority });
    }
    await loadQueue();
    queueReorderNotice("Row order saved.");
  } catch (error) {
    queueReorderNotice(`Could not reorder: ${error.message}. Refreshing saved order.`);
    await loadQueue();
  } finally {
    queueSaving = false;
    renderQueue();
    [...$("queue-sections").querySelectorAll(".reorder-handle")].find((button) =>
      rowId(button.closest("li")) === focusId)?.focus({ preventScroll: true });
  }
}

function addQueueReorderHandle(row) {
  const handle = el("button", { type: "button", class: "btn btn-quiet reorder-handle",
    text: "↕", "aria-label": "Reorder row. Use Arrow Up or Arrow Down.",
    title: "Drag to reorder, or use Arrow Up / Arrow Down" });
  row.prepend(handle);
  row.refs.reorder = handle;
  handle.addEventListener("keydown", (event) => {
    if (!["ArrowUp", "ArrowDown"].includes(event.key)) return;
    event.preventDefault();
    if (handle.disabled || queueDragging || !queueReorderAllowed()) return;
    const { rows, from } = queueDragRows(row);
    const up = event.key === "ArrowUp";
    const slot = queueDropSlot(rows, from, up ? from - 1 : from, up);
    if (slot) void moveQueueRow(row, slot.prev, slot.next);
  });
  handle.addEventListener("pointerdown", (event) => {
    if (event.button !== 0 || handle.disabled || queueDragging || !queueReorderAllowed()) return;
    event.preventDefault();
    const { pointerId } = event;
    const list = row.parentElement;
    const { rows, from } = queueDragRows(row);
    const pane = list.closest(".view");
    const scroller = getComputedStyle(pane).overflowY === "auto" ? pane : document.scrollingElement;
    const header = document.querySelector("header.top");
    const dock = document.querySelector(".dock");
    let { clientX: x, clientY: y } = event;
    let frame, marked, markedSide;
    queueDragging = true;
    row.classList.add("row-dragging");
    handle.setPointerCapture(pointerId);

    const inList = () => queueReorderAllowed() && list.contains(document.elementFromPoint(x, y));
    const scrollBounds = () => scroller === document.scrollingElement
      ? { top: header.getBoundingClientRect().bottom, bottom: dock.offsetHeight ? dock.getBoundingClientRect().top : innerHeight }
      : scroller.getBoundingClientRect();
    const slotAtPointer = () => {
      if (!inList() || rows.length === 0) return null;
      for (const [i, anchor] of rows.entries()) {
        const { top, bottom } = anchor.getBoundingClientRect();
        if (y >= bottom && i < rows.length - 1) continue;
        const before = y < (top + bottom) / 2;
        const bounds = scrollBounds();
        // The insertion line is centered in the gap, just beyond the card edge.
        const line = before ? top - 2 : bottom + 2;
        if (line <= bounds.top || line >= bounds.bottom) return null;
        return queueDropSlot(rows, from, i, before);
      }
      return null;
    };
    const indicate = (slot) => {
      if (marked === slot?.anchor && markedSide === slot?.side) return;
      marked?.removeAttribute("data-drop");
      marked = slot?.anchor;
      markedSide = slot?.side;
      if (marked) marked.dataset.drop = markedSide;
    };
    const refreshDrop = () => indicate(slotAtPointer());
    const scroll = () => {
      if (inList()) {
        const { top, bottom } = scrollBounds();
        const dy = y < top + 48 ? -10 : y > bottom - 48 ? 10 : 0;
        if (dy) scroller.scrollTop += dy;
      } else {
        indicate(null);
      }
      frame = requestAnimationFrame(scroll);
    };
    const move = (e) => {
      if (e.pointerId !== pointerId) return;
      ({ clientX: x, clientY: y } = e);
      refreshDrop();
    };
    const finish = (e) => {
      if (e.type !== "keydown" && e.pointerId !== pointerId) return;
      let slot = null;
      if (e.type === "pointerup") {
        ({ clientX: x, clientY: y } = e);
        slot = slotAtPointer();
      }
      cancelAnimationFrame(frame);
      handle.removeEventListener("pointermove", move);
      handle.removeEventListener("pointerup", finish);
      handle.removeEventListener("pointercancel", finish);
      handle.removeEventListener("lostpointercapture", finish);
      document.removeEventListener("keydown", cancel, true);
      document.removeEventListener("scroll", refreshDrop, true);
      row.classList.remove("row-dragging");
      indicate(null);
      queueDragging = false;
      if (handle.hasPointerCapture(pointerId)) handle.releasePointerCapture(pointerId);
      if (slot) void moveQueueRow(row, slot.prev, slot.next);
      renderQueue();
    };
    const cancel = (e) => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      e.stopPropagation();
      finish(e);
    };
    handle.addEventListener("pointermove", move);
    handle.addEventListener("pointerup", finish);
    handle.addEventListener("pointercancel", finish);
    handle.addEventListener("lostpointercapture", finish);
    document.addEventListener("keydown", cancel, true);
    document.addEventListener("scroll", refreshDrop, true);
    frame = requestAnimationFrame(scroll);
  });
}

function updateQueueReorderControls(node, items) {
  for (const row of node.refs.list.children) {
    const task = items.find((item) => item.id === rowId(row));
    row.refs.reorder.setAttribute("aria-label", `Reorder ${task.title || task.id}. Use Arrow Up or Arrow Down.`);
    row.refs.priorityDown.disabled = queueSaving || queueSection(task) === "running" || task.priority <= -2147483648;
    row.refs.priorityUp.disabled = queueSaving || queueSection(task) === "running" || task.priority >= 2147483647;
  }
}

/* ---- runs: one section, plus the folded-attempts count Backlog has no
   equivalent of ------------------------------------------------------- */
function createRunSection(def) {
  const section = createSection(def, state.runsCollapsed, RUNS_COLLAPSE_KEY);
  const folded = el("span", { class: "runs-section-folded" });
  section.refs.summary.append(folded);
  section.refs.folded = folded;
  return section;
}

function updateRunSection(node, heads, childrenOf) {
  const foldedTotal = heads.reduce((sum, run) => sum + (childrenOf.get(run.id) || []).length, 0);
  setText(node.refs.count, plural(heads.length, "run", "runs"));
  setText(node.refs.folded, foldedTotal
    ? `, ${plural(foldedTotal, "earlier attempt", "earlier attempts")} folded`
    : "");
  syncList(node.refs.list, heads, (r) => r.id, createRunRow,
    (row, run) => updateRunRow(row, run, childrenOf.get(run.id) || []),
    (run) => [run, ...(childrenOf.get(run.id) || [])]);
}

function syncRunSections(root, bySection, childrenOf) {
  syncSections(root, RUN_SECTIONS, bySection, createRunSection,
    (node, heads) => updateRunSection(node, heads, childrenOf));
}

/* ---- runs: one row, a card plus its folded-away earlier attempts ------- *
 * createRunCard()/updateRunCard() build and fill the card itself and are
 * left untouched; the folded list is a sibling appended to the same <li>,
 * because the card is a single <a> and an anchor may not contain another
 * interactive element. */
function createRunRow() {
  const row = createRunCard();
  const summary = el("summary", { class: "run-folded-summary" });
  const list = el("ul", { class: "run-folded-list" });
  const folded = el("details", { class: "run-folded advanced" }, summary, list);
  row.append(folded);
  row.refs.folded = folded;
  row.refs.foldedSummary = summary;
  row.refs.foldedList = list;
  return row;
}

function updateRunRow(row, run, children) {
  updateRunCard(row, run);
  const list = row.refs.foldedList;
  clear(list);
  for (const child of children) {
    const at = when(child.updated_at || child.created_at);
    list.append(el("li", {},
      el("a", { class: "run-folded-link", href: `#/runs/${child.id}` },
        el("span", { class: "run-folded-id", text: child.short || shortId(child.id) }),
        el("span", { class: "run-folded-status", text: child.waiting ? "waiting" : child.unmerged_by_design ? "unmerged" : String(child.status || "") }),
        el("time", { class: "run-folded-when", text: at.text, title: at.title }),
      ),
    ));
  }
  setText(row.refs.foldedSummary, children.length
    ? plural(children.length, "earlier attempt", "earlier attempts")
    : "");
  show(row.refs.folded, children.length > 0);
}

function renderRuns() {
  const runs = state.runs;
  const sectionsRoot = $("runs-sections");

  if (runs === null) {
    setText($("runs-count"), "Loading\u2026");
    show($("runs-scope-wrap"), false);
    show($("runs-filter"), false);
    show($("runs-state-chips"), false);
    if (!sectionsRoot.dataset.skeleton) {
      clear(sectionsRoot);
      const list = el("ol", { class: "cards" });
      for (let i = 0; i < 3; i += 1) {
        list.append(el("li", { class: "card skeleton" },
          el("div", { class: "bar", style: "width:34%" }),
          el("div", { class: "bar", style: "width:88%;height:18px" }),
          el("div", { class: "bar", style: "width:56%" }),
        ));
      }
      sectionsRoot.append(list);
      sectionsRoot.dataset.skeleton = "1";
    }
    return;
  }

  if (sectionsRoot.dataset.skeleton) {
    clear(sectionsRoot);
    delete sectionsRoot.dataset.skeleton;
  }

  const unreadable = Number(state.health && state.health.runs_unreadable) || 0;
  const unreadableNote = unreadable
    ? `${unreadable} unreadable`
    : "";

  const { heads, childrenOf } = foldRuns(runs);

  /* The box only makes sense once there is something to search; an empty
     history keeps its own "nothing has run yet" explanation. */
  const searchable = runs.length > 0 || unreadable > 0;
  /* Chips follow the search box, not runs.length: a history of only
     unreadable runs still finds hits, and those show only under "All". */
  show($("runs-state-chips"), searchable);
  if (searchable) renderRunStateChips(runs);
  show($("runs-search"), searchable);
  show($("runs-search-clear"), state.runsSearch !== "");

  /* Two hidings, on by default, both lifted by "all": a done run and an old
     attempt (isOrphanSuperseded, or a whole entry in childrenOf) are both
     "not what needs me right now", which is the whole reason this filter
     exists. supersededHidden exists only to keep the count honest — without
     it, runs-count would say "3 in flight" while quietly also having
     dropped a dozen cards the operator never asked to hide. */
  const passingState = heads.filter(matchesRunState);
  const stateFiltered = state.runsStateFilter === "all"
    ? passingState
    : passingState.filter((r) => !isOrphanSuperseded(r));
  const orphanHidden = passingState.length - stateFiltered.length;

  /* The tree stays built from every head regardless of the state chip, same
     as it already ignored the section/repo filter it sits beside — a chip
     that empties "Landed" out of the visible cards must not also erase the
     tree's own way of reaching Landed, or "all"/"done" become the only way
     back in even though the tree is the desktop's whole point. */
  renderRunsScope(buildRunsTree(groupBySection(heads)));
  renderRunsFilterBar();
  const searching = searchable && searchText("runs") !== "";
  const searchKind = searching ? state.search.runs.status : "idle";
  const filtered = stateFiltered.filter(matchesFilter);
  /* The search composes with the chips and the tree: a row must pass all of
     them. While a request is in flight the previous answer still applies; a
     failed one hides the list rather than pretending it was filtered. */
  /* While searching, rows are matched individually over every loaded run:
     a match inside a run folded under a newer attempt must surface as its own
     row, so nothing is folded for the duration. */
  const searchHits = state.search.runs.hits;
  const visible = !searching ? filtered
    : searchKind === "error" ? []
    : runs.filter((r) => searchHits.has(r.id) && passesRunFilters(r));

  /* Every list in childrenOf exists only because foldRuns resolved a
     superseded_by to a head on this page (see foldRuns above) — it is
     exactly as superseded as an orphan head is, so "all" is what shows it
     and anything else hides it, the same toggle isOrphanSuperseded answers
     to. Passing an empty map (rather than filtering each list) reuses
     updateRunRow's existing "nothing folded under this card" rendering
     instead of adding a second code path for the same outcome. */
  const foldedHidden = state.runsStateFilter === "all"
    ? 0
    : [...childrenOf.values()].reduce((sum, kids) => sum + kids.filter(matchesRunState).length, 0);
  const childrenForRender = state.runsStateFilter === "all" && !searching ? childrenOf : new Map();
  const extraShown = searching && searchKind !== "error" ? renderSearchExtras(runs) : (renderSearchExtras(null), 0);
  const searchShown = searching ? visible.length + extraShown : 0;
  renderSearchStatus("runs", $("runs-search-status"), "runs", searchShown);
  syncRunSections(sectionsRoot, groupBySection(visible), childrenForRender);

  const supersededHidden = orphanHidden + foldedHidden;

  const counts = runs.length === 0
    ? (unreadable ? `no readable runs, ${unreadableNote}` : "Nothing has run yet")
    : (() => {
        const countNoun = activeRunStateFilter().countNoun;
        const headline = countNoun === "runs"
          ? plural(visible.length, "run", "runs")
          : `${visible.length} ${countNoun}`;
        return [headline, supersededHidden ? `${supersededHidden} superseded hidden` : "", unreadableNote]
          .filter(Boolean)
          .join(", ");
      })();
  setText($("runs-count"), counts);

  // An unreadable run is still a run: offer the explanation instead of the
  // "file your first task" prompt, which would be wrong and confusing.
  show($("runs-empty"), runs.length === 0 && unreadable === 0);
  show($("runs-unreadable"), runs.length === 0 && unreadable > 0);
  // Runs exist, and at least one survives the state filter's own hiding, but
  // none of them are the state the operator picked — distinct from the tree
  // filter's empty state below, which only fires once the state filter has
  // already left something on the table for the tree to narrow further.
  show($("runs-state-empty"), runs.length > 0 && stateFiltered.length === 0 && !searching);
  show(
    $("runs-filter-empty"),
    stateFiltered.length > 0
      && Boolean(state.runsFilter.section || state.runsFilter.status)
      && filtered.length === 0
      && !searching,
  );
  markSelected();
}

/* ---- queue ------------------------------------------------------------- */
/* The badge for `Task::urgent`. Keyed on the field itself, never on priority:
   an urgent task can sit at priority 0. */
function urgentTag() {
  return el("span", { class: "tag tag-urgent", "data-tone": "rust", text: "urgent" });
}

/* The badge for `Task::immediate` (owner-selected immediate execution, stronger
   than urgent). Independent of `urgent` so both flags remain visible when set. */
function immediateTag() {
  return el("span", { class: "tag tag-immediate", "data-tone": "gold", text: "immediate" });
}

function taskAdmissionSummary(task) {
  const adm = task && task.admission;
  if (!adm || !adm.label) return null;
  const relevant = task.immediate === true
    || Boolean(adm.reservation_lane)
    || (task.urgent === true && Boolean(adm.blocker));
  if (!relevant) return null;
  return adm;
}

function createTaskCard() {
  const chipSlot = el("span");
  const immediate = immediateTag();
  const urgent = urgentTag();
  const admission = el("span", { class: "task-admission-status" });
  const priority = el("span", { class: "tag", "data-tone": "ink" });
  const permalink = el("a", { class: "card-permalink" });
  /* `solo` runs one implementer straight into review instead of the usual
     multi-agent competition - a fact about how the task will be spent that a
     card must show, the same way priority is shown, rather than something
     only visible by opening the full instruction. */
  const solo = el("span", { class: "tag", "data-tone": "teal", text: "solo" });
  const followup = el("span", { class: "tag", "data-tone": "ink", text: "follow-up" });
  const whenSlot = el("time", { class: "card-when" });
  const title = el("h2", { class: "card-title" });
  const source = el("a", { class: "task-source" });
  const repo = el("span", { class: "repo" });
  const attempts = el("span");
  const outcome = el("span");
  const meta = el("div", { class: "card-meta" }, source, repo, attempts, outcome);
  const note = el("p", { class: "card-note" });
  const snippet = el("p", { class: "card-snippet", hidden: true });
  const error = el("pre", { class: "err" });
  const instruction = el("details", { class: "advanced" },
    el("summary", { text: "Full instruction" }),
    el("div", { class: "instruction md" }));
  /* `Task::answers` is history, not a decision waiting to be made - the
     operator already settled these, possibly attempts ago - so it reads next
     to the instruction as a record, not among the actions below. */
  const answersList = el("dl", { class: "task-answers" });
  const answers = el("details", { class: "advanced" },
    el("summary", { text: "Resolved questions" }),
    answersList);
  const runLink = el("a", { class: "task-run-link" });
  meta.append(runLink);
  /* Priority is a step, not a typed value: the operator wants "ahead of
     that other one", not to compose a number. +1/-1 both reach the same
     places a competing task's priority already sits. */
  const priorityDown = el("button", { class: "btn btn-quiet btn-step", type: "button", text: "−" });
  const priorityUp = el("button", { class: "btn btn-quiet btn-step", type: "button", text: "+" });
  const priorityValue = el("span", { class: "task-priority-value" });
  const priorityBox = el("span", { class: "task-priority-box" }, priorityDown, priorityValue, priorityUp);
  const editBtn = el("button", { class: "btn btn-quiet", type: "button", text: "Edit" });
  const immediateBox = el("span", { class: "task-immediate-box" });
  const urgentBox = el("span", { class: "task-urgent-box" });
  const holdBox = el("span", { class: "task-hold-box" });
  const doneBox = el("span", { class: "task-done-box" });
  const deleteBox = el("span", { class: "task-delete-box" });
  const actionMenu = el("details", { class: "task-action-menu" },
    el("summary", { class: "btn btn-quiet", text: "Actions" }),
    el("div", { class: "task-menu-items" }, immediateBox, urgentBox, holdBox, doneBox, deleteBox));
  actionMenu.addEventListener("keydown", (event) => {
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      actionMenu.open = false;
      actionMenu.querySelector("summary").focus();
    }
  });
  const actions = el("div", { class: "card-actions task-card-actions" },
    priorityBox, editBtn, actionMenu);

  const card = el("li", { class: "card task-card", "data-press": "" },
    el("div", { class: "card-top" }, chipSlot, immediate, urgent, admission, priority, solo, followup, permalink, whenSlot),
    title, meta, note, snippet, error, instruction, answers, actions,
  );
  /* Tapping the card body opens the task page; anything interactive inside it
     (buttons, links, the details disclosures, selectable text) keeps its own
     behaviour. */
  title.classList.add("is-link");
  const openTask = () => {
    if (card.dataset.taskId) location.hash = `#/tasks/${encodeURIComponent(card.dataset.taskId)}`;
  };
  title.addEventListener("click", openTask);
  /* The keyboard's way in: in the two-pane layout the whole row selects, and
     the title is the one element of it that can take focus. */
  title.tabIndex = 0;
  title.setAttribute("role", "link");
  title.addEventListener("keydown", (event) => {
    if (event.key === "Enter") openTask();
  });
  /* Two-pane layout only: a dense row is one big target, like a run or chat
     row. Anything interactive inside it keeps its own behaviour. */
  card.addEventListener("click", (event) => {
    if (!(splitMedia && splitMedia.matches)) return;
    /* Inspect the original path: an action may replace its own button before
       this listener runs. `contains(event.target)` then loses that action.
       Stop at the card so an enclosing section's <details> does not count. */
    for (const node of event.composedPath()) {
      if (node === card) break;
      if (node instanceof Element && node.matches("a, button, input, select, textarea, summary, details, pre, label, .is-link")) return;
    }
    if (window.getSelection && String(window.getSelection())) return;
    openTask();
  });
  card.refs = {
    card, chipSlot, immediate, urgent, admission, priority, solo, followup, permalink, whenSlot, title, source, repo, attempts,
    outcome, note, snippet, error, instruction, answers, answersList, runLink, actionMenu,
    priorityDown, priorityUp, priorityValue, editBtn, immediateBox, urgentBox, holdBox, doneBox, deleteBox,
  };
  addQueueReorderHandle(card);
  return card;
}

function updateTaskCard(row, task) {
  const r = row.refs;
  const status = String(task.status_str || task.status || "");
  const meta = TASK_STATUS[status] || {};
  row.toggleAttribute("data-upgrade-resume", Boolean(task.upgrade_resume_at));
  row.refs.reorder.disabled = !queueReorderAllowed() || status === "running" || row.hasAttribute("data-upgrade-resume");

  setAttr(r.card, "data-tone", toneOf(status, TASK_STATUS));
  /* The full id, a stable hook for jumpToTask() that does not depend on
     syncList's own data-key. */
  setAttr(r.card, "data-task-id", task.id);
  renderSnippet(r.snippet, searchHit("tasks", task.id));
  setText(r.permalink, shortId(task.id));
  setAttr(r.permalink, "href", `#/queue/${encodeURIComponent(task.id)}`);
  setAttr(r.permalink, "aria-label", `Link to task ${task.id}`);
  setAttr(r.actionMenu.querySelector("summary"), "aria-label", `Actions for task ${task.title || task.id}`);

  setChip(r.chipSlot, status, TASK_STATUS);

  show(r.immediate, task.immediate === true);
  show(r.urgent, task.urgent === true);
  const adm = taskAdmissionSummary(task);
  setText(r.admission, adm ? adm.label : "");
  setAttr(r.admission, "data-state", adm ? adm.state : null);
  show(r.admission, Boolean(adm));

  const priority = Number(task.priority) || 0;
  setText(r.priority, priority > 0 ? `priority +${priority}` : `priority ${priority}`);
  setAttr(r.priority, "data-tone", priority > 0 ? "rust" : "ink");
  show(r.priority, priority !== 0);

  show(r.solo, Boolean(task.solo));
  show(r.followup, Boolean(task.followup));

  const at = when(task.updated_at || task.created_at);
  setText(r.whenSlot, at.text);
  setAttr(r.whenSlot, "datetime", task.updated_at || task.created_at);
  setAttr(r.whenSlot, "title", `updated ${at.title}`);

  setText(r.title, task.title || task.instruction || task.id);
  setText(r.source, task.source_label || "");
  /* An agent-filed task names the run or chat that filed it right in its
     label ("chat@a1b2", "implement@5dae"), so the label becomes the link. The
     href rule lives in the API (`source_link`). It is cleared when the task
     has none, so a recycled card never keeps another task's link. */
  const link = sourceLinkOf(task);
  setAttr(r.source, "href", link ? link.href : null);
  const repoName = typeof task.repo === "string" ? task.repo.split(/[\\/]/).filter(Boolean).pop() : "";
  setText(r.repo, repoName || "");
  setAttr(r.repo, "title", task.repo || "");

  const attempts = Number(task.attempts) || 0;
  setText(r.attempts, attempts ? plural(attempts, "attempt", "attempts") : "");
  show(r.attempts, attempts > 0);
  separate(r.attempts.parentNode);

  /* A held task's note gains whatever the operator said it is waiting on;
     a blocked task's note gains `block_reason`, the daemon's own explanation
     of the dependency (`main.rs`'s `magi task show` calls this "why"). Only
     one of the two is ever set, since a task is either held or blocked. */
  const waitingOn = task.hold_reason || task.block_reason;
  let noteText = waitingOn && meta.note
    ? `${meta.note} Waiting on: ${waitingOn}`
    : meta.note || (waitingOn ? `Waiting on: ${waitingOn}` : "");
  if (status === "parked" && task.park_reason) noteText = `${meta.note} ${task.park_reason}`;
  if (status === "held" && (task.machine_hold_cause && task.machine_hold_cause.kind === "disk_capacity")) {
    noteText = `Disk wait (automatically monitored). Capacity and output reservations are rechecked before resuming. ${waitingOn || ""}`;
  }

  /* `status_str` alone decides whether the dependency breakdown gets added -
     never the mere presence of `blocked_by`/`block_reason`. Both fields can
     still be sitting on a task the daemon just released (`Task::hold_manual`,
     `Task::hold_machine` and `Task::succeed` all clear them, but only once
     the mutation lands), and reading them ahead of `status_str` would relabel
     that gap as a dependency wait instead of whatever it actually is now. */
  if (status === "blocked") {
    const tasksById = new Map((state.queue || []).map((t) => [t.id, t]));
    const questionsById = state.questions === null
      ? null
      : new Map(state.questions.map((q) => [q.id, q]));
    const { tasks: depTasks, questions: depQuestions, unknown } =
      classifyBlockedBy(task.blocked_by, tasksById, questionsById);
    const parts = [];
    if (depTasks.length) parts.push(plural(depTasks.length, "task", "tasks"));
    if (depQuestions.length) parts.push(plural(depQuestions.length, "question", "questions"));
    if (unknown.length) parts.push(plural(unknown.length, "unresolved dependency", "unresolved dependencies"));
    if (parts.length) noteText = `${noteText} Waiting on ${parts.join(" and ")}.`;
    /* `waits_on` is built server-side (`blockers::Inventory`), chain included,
       so a 6081 -> 4135 -> 9db7 chain reads at a glance with no recursion
       here. A non-empty `stuck_roots` means nothing in the loop will run it. */
    const waitsOn = Array.isArray(task.waits_on) ? task.waits_on : [];
    if (waitsOn.length) noteText = `${noteText} Blocked on ${waitsOn.join(", ")}.`;
    const stuckRoots = Array.isArray(task.stuck_roots) ? task.stuck_roots : [];
    if (stuckRoots.length) {
      noteText = `${noteText} Stuck: nothing will run ${stuckRoots.join(", ")} - answer its question in Questions, or release it.`;
    }
  }
  linkify(r.note, noteText, { replace: true });
  show(r.note, Boolean(noteText));
  /* A very long note is clamped to a few lines; tapping it toggles the full
     text. The class is only ever added here, so an expanded note stays
     expanded across refreshes. */
  r.note.classList.add("note-clamp");
  if (!r.note.dataset.clampWired) {
    r.note.dataset.clampWired = "1";
    r.note.addEventListener("click", (event) => {
      if (event.target.closest("a")) return;
      r.note.classList.toggle("expanded");
    });
  }

  linkify(r.error, task.last_error || "", { replace: true });
  show(r.error, Boolean(task.last_error));

  const full = task.instruction || "";
  const instructionBox = r.instruction.querySelector(".instruction");
  if (instructionBox.dataset.forTask !== task.id) {
    instructionBox.dataset.forTask = task.id;
    renderMd(instructionBox, task.instruction_md);
  }
  show(r.instruction, full.trim() !== (task.title || "").trim() && full !== "");

  const resolvedAnswers = Array.isArray(task.answers) ? task.answers : [];
  clear(r.answersList);
  for (const a of resolvedAnswers) {
    r.answersList.append(
      el("dt", { text: a.question }),
      el("dd", { text: a.answer }),
    );
  }
  show(r.answers, resolvedAnswers.length > 0);

  const runs = Array.isArray(task.runs) ? task.runs : [];
  const latest = runs.length ? runs[runs.length - 1] : null;
  if (latest) {
    setAttr(r.runLink, "href", `#/queue/${encodeURIComponent(task.id)}/runs/${latest}`);
    setText(r.runLink, `Run ${shortId(latest)}`);
  }
  show(r.runLink, Boolean(latest));

  /* A task reads `done` the moment its run reaches a terminal success, and
     `ready` is one of those - the winner passed the gate but was never merged,
     because the run was configured not to. Side by side that looked like the
     Queue and the Runs page disagreeing, and it hid the fact that there is
     still something to land. Joined from the runs already loaded, so this
     costs no request and says nothing when the run is too old to be in the
     list. */
  const run = latest ? (state.runs || []).find((x) => x.id === latest) : null;
  const outcome = run && status === "done" && run.status !== "merged"
    ? `run ended ${run.status} — nothing merged it`
    : "";
  setText(r.outcome, outcome);
  show(r.outcome, Boolean(outcome));
  separate(r.outcome.parentNode);

  /* Priority only ever changes something for a task the loop could still
     claim; a running task has already left that pool (see
     `Task::set_priority`'s doc), so the buttons are disabled rather than
     left to round-trip a 4xx. */
  renderTaskImmediateBox(task, r.immediateBox);
  renderTaskUrgentBox(task, r.urgentBox);
  setText(r.priorityValue, `Priority ${Number(task.priority) || 0}`);
  const priorityNow = Number(task.priority) || 0;
  r.priorityDown.disabled = status === "running";
  r.priorityUp.disabled = status === "running";
  setAttr(r.priorityDown, "aria-label", `Lower priority of ${task.title || task.id}`);
  setAttr(r.priorityUp, "aria-label", `Raise priority of ${task.title || task.id}`);
  r.priorityDown.onclick = () => changePriority(task.id, priorityNow - 1);
  r.priorityUp.onclick = () => changePriority(task.id, priorityNow + 1);

  const editable = status === "queued" || status === "held";
  r.editBtn.disabled = !editable;
  setAttr(
    r.editBtn,
    "title",
    editable ? "" : "Only a queued or held task's instruction can be edited.",
  );
  r.editBtn.onclick = () => openTaskEdit(task);

  const host = cardHost(row, task);
  // Keep confirmation nodes intact across polling, including focus and pending buttons.
  for (const [key, render] of [["hold", renderTaskHoldBox], ["done", renderTaskDoneBox], ["delete", renderTaskDeleteBox]]) {
    const box = r[`${key}Box`];
    const signature = `${status}:${host.armed(key)}:${key === "done" && host.armed("doneDiscard")}`;
    if (box.dataset.signature !== signature) {
      box.dataset.signature = signature;
      render(host, task, box);
    }
  }
}

/* The Queue card and the task detail's actions sheet render the same Hold /
   Done / Delete controls. A host says where each one keeps its two-step
   state and where the outcome goes, so the rules exist once:
     armed(key)    is this two-step control open?
     set(key, on)  open / close it and redraw
     focus()       should a freshly drawn control take focus?
     reason / setReason   the Hold reason typed so far
     refresh(id)   a change landed
     error(msg)    a change was refused
     deleted(id)   the task is gone */
function cardHost(row, task) {
  const cap = (key) => key[0].toUpperCase() + key.slice(1);
  return {
    armed: (key) => row.dataset[`armed${cap(key)}`] === "1",
    set: (key, on) => {
      row.dataset[`armed${cap(key)}`] = on ? "1" : "";
      row.taskActionFocus = on;
      if (on) row.refs.actionMenu.open = true;
      if (key === "hold" && !on) row.taskHoldReason = "";
      if (key === "done" && !on) {
        row.taskCompletionReason = ""; row.taskDiscard = false;
        row.dataset.armedDoneDiscard = "";
        doneWarnings.delete(task.id);
      }
      const latest = (state.queue || []).find((t) => t.id === task.id) || task;
      updateTaskCard(row, latest);
    },
    focus: () => {
      const focus = row.taskActionFocus;
      row.taskActionFocus = false;
      return focus;
    },
    reason: () => row.taskHoldReason || "",
    setReason: (reason) => { row.taskHoldReason = reason; },
    completionReason: () => row.taskCompletionReason || "",
    setCompletionReason: (reason) => { row.taskCompletionReason = reason; },
    discard: () => Boolean(row.taskDiscard),
    setDiscard: (discard) => { row.taskDiscard = discard; },
    refresh: () => refreshTask(task.id),
    error: (msg) => fail(msg),
    deleted: () => loadQueue(),
  };
}

/* Hold takes an optional reason, so unlike release it is not a single tap:
   the first tap opens a short text field rather than acting immediately,
   the same two-step shape delete already uses but for input instead of
   confirmation. Release stays one tap - there is nothing to ask it. */
function renderTaskHoldBox(host, task, box) {
  const status = String(task.status_str || task.status || "");
  clear(box);
  if (status === "done") return;

  if (status === "held") {
    const release = el("button", {
      class: "btn btn-quiet",
      type: "button",
      text: "Release",
      onclick: () => mutateTask(task.id, "release", release, host),
    });
    setAttr(release, "aria-label", `Release task ${task.title || task.id}`);
    box.append(release);
    return;
  }

  if (host.armed("hold")) {
    const reasonInput = el("input", {
      type: "text",
      placeholder: "What is this waiting on? (optional)",
    });
    if (host.reason) reasonInput.value = host.reason();
    if (host.setReason) reasonInput.addEventListener("input", () => host.setReason(reasonInput.value));
    const cancel = el("button", {
      class: "btn btn-quiet",
      type: "button",
      text: "Cancel",
      onclick: () => host.set("hold", false),
    });
    const confirm = el("button", {
      class: "btn btn-quiet",
      type: "button",
      text: "Hold",
      onclick: () => holdTask(task.id, reasonInput.value, host, confirm),
    });
    box.append(
      el("div", { class: "stakes-confirm" },
        reasonInput,
        el("div", { class: "stakes-row" }, cancel, confirm),
      ),
    );
    if (host.focus()) requestAnimationFrame(() => reasonInput.focus({ preventScroll: true }));
  } else {
    const hold = el("button", {
      class: "btn btn-quiet",
      type: "button",
      text: "Hold…",
      disabled: status === "running",
      onclick: () => host.set("hold", true),
    });
    setAttr(hold, "aria-label", `Hold task ${task.title || task.id}`);
    box.append(hold);
  }
}

async function holdTask(id, reason, host, button) {
  const label = button.textContent;
  button.disabled = true;
  setText(button, "…");
  try {
    await postJson(API.hold(id), reason.trim() ? { reason: reason.trim() } : undefined);
    ok();
    announce(`Task ${shortId(id)} held.`);
    host.set("hold", false);
    await host.refresh(id);
  } catch (error) {
    setText(button, label);
    button.disabled = false;
    host.error(`Could not hold task ${shortId(id)}: ${error.message}`);
  }
}

/* Both completion and reopening preserve the append-only audit trail. */
const doneWarnings = new Map();

function renderTaskDoneBox(host, task, box) {
  const status = String(task.status_str || task.status || "");
  const reopening = status === "done";
  const discardWarning = !reopening && host.armed("doneDiscard");
  clear(box);
  if (host.armed("done")) {
    const reason = el("input", {
      type: "text",
      placeholder: reopening ? "Why reopen? (required)" : "Completion reason (optional)",
      "aria-label": reopening ? "Reopen reason" : "Completion reason",
      value: host.completionReason(),
    });
    reason.addEventListener("input", () => host.setCompletionReason(reason.value));
    const discard = el("input", { type: "checkbox", checked: host.discard() });
    discard.addEventListener("change", () => host.setDiscard(discard.checked));
    const cancel = el("button", {
      class: "btn btn-quiet", type: "button", text: "Cancel",
      onclick: () => host.set("done", false),
    });
    const confirm = el("button", {
      class: "btn btn-quiet", type: "button",
      text: reopening ? "Reopen to Held" : discardWarning ? "Yes, close and discard" : "Yes, mark done",
      onclick: () => doneTask(task.id, host, confirm, reopening, reason.value, discardWarning || discard.checked),
    });
    const form = el("div", { class: "stakes-confirm" },
      el("p", { class: "hint", text: reopening
        ? "Reopens to Held, not execution. Successful runs or merged PRs cannot be reopened; unknown run or forge state is refused. History is kept."
        : "Keeps the task and records who closed it, why, and its run state. Done does not mean the PR merged." }),
      reason,
    );
    if (discardWarning) {
      form.append(el("p", { class: "stakes-warn", text: doneWarnings.get(task.id) }),
        el("p", { class: "hint", text: "Closing keeps the run and branches but stops task execution. You can reopen to Held later. Give a reason to discard." }));
    } else if (!reopening) form.append(el("label", { class: "task-discard" }, discard,
      "Discard unfinished work (required if not proven merged); give a reason."));
    form.append(el("div", { class: "stakes-row" }, cancel, confirm));
    box.append(form);
    if (host.focus()) requestAnimationFrame(() => reason.focus({ preventScroll: true }));
  } else {
    const done = el("button", {
      class: "btn btn-quiet", type: "button",
      text: reopening ? "Reopen to Held…" : "Mark done…",
      onclick: () => host.set("done", true),
    });
    setAttr(done, "aria-label", `${reopening ? "Reopen" : "Mark done"} task ${task.title || task.id}`);
    box.append(done);
  }
}

async function doneTask(id, host, button, reopening, reason, discard) {
  reason = reason.trim();
  if (reopening && !reason) {
    host.error("Give a reason to reopen this task.");
    return;
  }
  const label = button.textContent;
  button.disabled = true;
  setText(button, "…");
  try {
    await postJson(reopening ? API.reopenTask(id) : API.doneTask(id),
      reopening ? { reason } : { reason: reason || null, discard });
    ok();
    announce(`Task ${shortId(id)} ${reopening ? "reopened to Held" : "marked done"}.`);
    host.set("done", false);
    await host.refresh(id);
  } catch (error) {
    setText(button, label);
    button.disabled = false;
    if (!reopening && !discard && /use --discard to explicitly abandon unfinished work/.test(error.message)) {
      doneWarnings.set(id, error.message);
      host.set("doneDiscard", true);
      return;
    }
    host.error(`Could not ${reopening ? "reopen" : "mark done"} task ${shortId(id)}: ${error.message}`);
  }
}

/* Two-step delete: first tap arms, second tap sends the DELETE request.
   Cancel takes the position of the initial button and receives focus. */
function renderTaskDeleteBox(host, task, box) {
  const status = String(task.status_str || task.status || "");
  clear(box);
  if (host.armed("delete")) {
    const cancel = el("button", {
      class: "btn btn-quiet",
      type: "button",
      text: "Cancel",
      onclick: () => host.set("delete", false),
    });
    const confirm = el("button", {
      class: "btn btn-quiet",
      type: "button",
      text: "Delete now",
      onclick: () => deleteTask(task.id, host),
    });
    box.append(
      el("div", { class: "stakes-confirm" },
        el("p", { class: "stakes-warn", text: "Deletes the task file. Its id, who filed it, and any run history go with it and cannot be recovered." }),
        el("div", { class: "stakes-row" }, cancel, confirm),
      ),
    );
    if (host.focus()) requestAnimationFrame(() => cancel.focus({ preventScroll: true }));
  } else {
    const del = el("button", {
      class: "btn btn-quiet",
      type: "button",
      text: "Delete…",
      disabled: status === "running",
      onclick: () => host.set("delete", true),
    });
    setAttr(del, "aria-label", `Delete task ${task.title || task.id}`);
    box.append(del);
  }
}

/* A change to one task: the Queue, and the detail page when it is that task. */
async function refreshTask(id) {
  cancelDetailSections(`task:${id}:`);
  const jobs = [loadQueue()];
  if (state.taskDetail.id === id) jobs.push(loadTask(id));
  await Promise.all(jobs);
}

const urgentPending = new Set();
const immediatePending = new Set();

function renderTaskImmediateBox(task, box, host = null, detailed = false) {
  clear(box);
  const status = String(task.status_str || task.status || "");
  const enabled = task.immediate === true;
  const button = el("button", {
    class: "btn btn-quiet", type: "button",
    text: `Immediate: ${enabled ? "on" : "off"}${immediatePending.has(task.id) ? " (saving…)" : ""}`,
    disabled: immediatePending.has(task.id) || !["queued", "held"].includes(status),
    onclick: () => changeImmediate(task.id, !enabled, host),
  });
  setAttr(
    button,
    "title",
    "Owner-only immediate execution dispatches on the next poll even when ordinary and urgent lanes are full, without parking existing workers. No concurrency cap (may increase resource and quota usage); dependencies, holds, disk admission, coordination, resource checks, and merge approvals still apply.",
  );
  setAttr(button, "aria-pressed", String(enabled));
  setAttr(button, "aria-label", `Immediate: ${enabled ? "on" : "off"} for ${task.title || task.id}`);
  box.append(button);
  if (detailed) {
    const note = enabled
      ? "Immediate has no concurrency cap and may increase CPU, disk, and quota usage; safety gates (dependencies, holds, disk admission, coordination, resource checks, merge approvals) still apply. Turning it off preserves any saved urgent setting."
      : "Dispatches on the next poll even when ordinary and urgent lanes are full, without parking existing workers. No concurrency cap; safety gates still apply.";
    box.append(el("p", { class: "hint", text: note }));
  }
}

async function changeImmediate(id, immediate, host = null) {
  if (immediatePending.has(id)) return;
  immediatePending.add(id);
  renderQueue();
  renderTask();
  try {
    const saved = await postJson(API.immediate(id), { immediate });
    if (state.queue) state.queue = state.queue.map((task) => task.id === id ? saved : task);
    if (state.taskDetail.id === id) state.taskDetail.task = { ...state.taskDetail.task, ...saved };
    ok();
    announce(`Task ${shortId(id)} immediate ${saved.immediate ? "enabled" : "disabled"}.`);
    await refreshTask(id);
  } catch (error) {
    const msg = `Could not change immediate for task ${shortId(id)}: ${error.message}`;
    if (host) host.error(msg); else fail(msg);
  } finally {
    immediatePending.delete(id);
    renderQueue();
    renderTask();
  }
}

function renderTaskUrgentBox(task, box, host = null) {
  clear(box);
  const status = String(task.status_str || task.status || "");
  const enabled = task.urgent === true;
  const button = el("button", {
    class: "btn btn-quiet", type: "button",
    text: `Urgent: ${enabled ? "on" : "off"}${urgentPending.has(task.id) ? " (saving…)" : ""}`,
    disabled: urgentPending.has(task.id) || !["queued", "held"].includes(status),
    onclick: () => changeUrgent(task.id, !enabled, host),
  });
  setAttr(button, "title", "Urgent uses one additional run slot. Only unclaimed queued or held tasks can change it; held tasks stay held.");
  setAttr(button, "aria-pressed", String(enabled));
  setAttr(button, "aria-label", `Urgent: ${enabled ? "on" : "off"} for ${task.title || task.id}`);
  box.append(button);
}

async function changeUrgent(id, urgent, host = null) {
  if (urgentPending.has(id)) return;
  urgentPending.add(id);
  renderQueue();
  renderTask();
  try {
    const saved = await postJson(API.urgent(id), { urgent });
    if (state.queue) state.queue = state.queue.map((task) => task.id === id ? saved : task);
    if (state.taskDetail.id === id) state.taskDetail.task = { ...state.taskDetail.task, ...saved };
    ok();
    announce(`Task ${shortId(id)} urgent ${saved.urgent ? "enabled" : "disabled"}.`);
    await refreshTask(id);
  } catch (error) {
    const msg = `Could not change urgent for task ${shortId(id)}: ${error.message}`;
    if (host) host.error(msg); else fail(msg);
  } finally {
    urgentPending.delete(id);
    renderQueue();
    renderTask();
  }
}

async function changePriority(id, priority, host = null) {
  try {
    await postJson(API.priority(id), { priority });
    ok();
    announce(`Task ${shortId(id)} priority set to ${priority}.`);
    await refreshTask(id);
  } catch (error) {
    const msg = `Could not change priority of task ${shortId(id)}: ${error.message}`;
    if (host) host.error(msg); else fail(msg);
  }
}

async function deleteTask(id, host) {
  try {
    await deleteReq(API.deleteTask(id));
    ok();
    announce(`Task ${shortId(id)} removed.`);
    await host.deleted(id);
  } catch (error) {
    host.set("delete", false);
    host.error(`Could not delete task ${shortId(id)}: ${error.message}`);
  }
}

async function mutateTask(id, action, button, host) {
  const label = button.textContent;
  button.disabled = true;
  setText(button, "…");
  try {
    await withPending([button], () => postJson(action === "hold" ? API.hold(id) : API.release(id)));
    ok();
    announce(`Task ${shortId(id)} ${action === "hold" ? "held" : "released"}.`);
    await host.refresh(id);
  } catch (error) {
    setText(button, label);
    button.disabled = false;
    host.error(`Could not ${action} task ${shortId(id)}: ${error.message}`);
  }
}

/* ---- queue: grouping into sections ------------------------------------- *
 * The flat, priority-then-recency list stops being readable once a few
 * dozen tasks pile up (in practice: mostly `held`), so it is split into what
 * an operator actually wants to see first: what's running, what's next,
 * what's blocked on something else, what's parked, what's finished. `queued`
 * and `failed` share a section because both are `TaskStatus::runnable` in
 * src/queue.rs - the loop could pick up either next - and the card's own
 * chip/tone/error already tell them apart, so a second section would only
 * duplicate that distinction. */
const QUEUE_SECTIONS = [
  { key: "running", label: "Running", defaultOpen: true },
  { key: "upgrade", label: "Upgrade resumes — fixed ahead of ordinary priority", defaultOpen: true },
  { key: "upnext", label: "Up next", defaultOpen: true },
  /* Distinct from `held`: a blocked task was not taken out of the loop by
     hand, it is waiting on another task or question and moves on its own the
     moment `Task::unblock` clears it - see the dependency graph above the
     list, which draws exactly this section's tasks. */
  { key: "blocked", label: "Blocked", defaultOpen: false },
  { key: "held", label: "Held", defaultOpen: false },
  { key: "done", label: "Done", defaultOpen: false },
];

function queueSection(task) {
  if (task.upgrade_resume_at) return "upgrade";
  const status = String(task.status_str || task.status || "");
  if (status === "running") return "running";
  if (status === "queued" || status === "failed" || status === "parked") return "upnext";
  if (status === "blocked") return "blocked";
  if (status === "held") return "held";
  return "done";
}

/* Sections follow QUEUE_SECTIONS; rows follow dispatch order, including
   upgrade resumes ahead of ordinary priority-then-oldest ordering. */
function groupQueueBySection(tasks) {
  const bySection = new Map(QUEUE_SECTIONS.map((s) => [s.key, []]));
  for (const task of [...tasks].sort(queueOrder)) bySection.get(queueSection(task)).push(task);
  return bySection;
}

/* ---- queue: toolbar filters --------------------------------------------- *
 * Scope (section ± repo) and a state chip, ANDed, sharing syncScopeSelect /
 * syncStateChips with Runs. In memory only, like Runs. */
const QUEUE_STATE_FILTERS = [
  { key: "active", label: "Active", match: (task) => queueSection(task) !== "done" },
  { key: "all", label: "All", match: () => true },
];

/* Same derivation as the task card's repo label. */
function queueRepoName(task) {
  return String(task.repo || "").split(/[\\/]/).filter(Boolean).pop() || "(unknown)";
}

function matchesQueueState(task) {
  const def = QUEUE_STATE_FILTERS.find((f) => f.key === state.queueStateFilter) || QUEUE_STATE_FILTERS[0];
  return def.match(task);
}

function matchesQueueScope(task) {
  const { section, repo } = state.queueFilter;
  if (!section) return true;
  if (queueSection(task) !== section) return false;
  return !repo || queueRepoName(task) === repo;
}

function passesQueueFilters(task) {
  return matchesQueueState(task) && matchesQueueScope(task);
}

function queueScopeCompatible(section, key) {
  const def = QUEUE_STATE_FILTERS.find((f) => f.key === key);
  return !def || section !== "done" || def.match({ status_str: "done" });
}

function buildQueueTree(tasks) {
  return buildScopeSections(groupQueueBySection(tasks), QUEUE_SECTIONS, queueRepoName);
}

function selectQueueScope(value) {
  const [section, repo] = parseScopeValue(value);
  state.queueFilter = section ? { section, repo: repo || null } : { section: null, repo: null };
  if (section && !queueScopeCompatible(section, state.queueStateFilter)) state.queueStateFilter = "all";
  renderQueue();
}

function selectQueueStateFilter(key) {
  if (state.queueStateFilter === key) return;
  state.queueStateFilter = key;
  if (state.queueFilter.section && !queueScopeCompatible(state.queueFilter.section, key)) {
    state.queueFilter = { section: null, repo: null };
  }
  renderQueue();
}

function clearQueueFilters() {
  state.queueFilter = { section: null, repo: null };
  state.queueStateFilter = "all";
  renderQueue();
}

function clearQueueSearchBox() {
  state.queueSearch = "";
  const input = $("queue-search-input");
  if (input) input.value = "";
  state.queueSearchJump = null;
}

/* Makes a task findable: drops a search and whatever filters hide it.
   Returns true when something changed and the caller must re-render. */
function revealQueueTask(id) {
  let changed = false;
  if (state.queueSearch.trim() !== "") {
    clearQueueSearchBox();
    changed = true;
  }
  const task = (state.queue || []).find((t) => t.id === id);
  if (task && !passesQueueFilters(task)) {
    if (!matchesQueueState(task)) state.queueStateFilter = "all";
    if (!matchesQueueScope(task)) state.queueFilter = { section: null, repo: null };
    changed = true;
  }
  return changed;
}

/* Same for a whole section (stats tile): search, scope and a chip that would
   hide the section are all dropped. */
function revealQueueSectionFilters(key) {
  let changed = false;
  if (state.queueSearch.trim() !== "") {
    clearQueueSearchBox();
    changed = true;
  }
  if (state.queueFilter.section || state.queueFilter.repo) {
    state.queueFilter = { section: null, repo: null };
    changed = true;
  }
  if (!queueScopeCompatible(key, state.queueStateFilter)) {
    state.queueStateFilter = "all";
    changed = true;
  }
  return changed;
}

function jumpToTaskRevealing(id) {
  if (jumpToTask(id)) return;
  if (revealQueueTask(id)) {
    renderQueue();
    jumpToTask(id);
  }
}

function createQueueSection(def) {
  return createSection(def, state.queueCollapsed, QUEUE_COLLAPSE_KEY);
}

function updateQueueSection(node, tasks) {
  setText(node.refs.count, plural(tasks.length, "task", "tasks"));
  syncList(node.refs.list, tasks, (t) => t.id, createTaskCard, updateTaskCard);
  updateQueueReorderControls(node, tasks);
}

function syncQueueSections(root, bySection) {
  syncSections(root, QUEUE_SECTIONS, bySection, createQueueSection, updateQueueSection);
}

/* ---- full-text search --------------------------------------------------- *
 * The server (GET /api/search) matches every term, case-insensitively, against
 * all the text a run or task holds and answers with ids plus a snippet cut
 * into plain pieces. Nothing here builds markup from them: pieces become text
 * nodes, matches become <mark> elements. */
const SEARCH_DEBOUNCE_MS = 250;

function searchText(scope) {
  const text = scope === "runs" ? state.runsSearch
    : scope === "chats" ? state.talksSearch
    : state.queueSearch;
  return text.trim();
}

function resetSearch(scope) {
  const s = state.search[scope];
  clearTimeout(s.timer);
  s.timer = null;
  s.seq += 1;
  Object.assign(s, { status: "idle", forText: "", hits: new Map(), total: 0, truncated: false, unreadable: 0, error: "" });
}

function renderSearchScope(scope, allowSearchJump = false) {
  if (scope === "runs") renderRuns();
  else if (scope === "chats") renderTalks();
  else renderQueue(allowSearchJump);
}

/* Called on every keystroke: debounces, and never touches the input itself, so
   focus and the typed text survive every re-render. */
function scheduleSearch(scope) {
  const text = searchText(scope);
  if (text === "") {
    resetSearch(scope);
    return;
  }
  const s = state.search[scope];
  clearTimeout(s.timer);
  s.status = "loading";
  s.seq += 1; // a reply still in flight answers an older query
  s.timer = setTimeout(() => runSearch(scope, true), SEARCH_DEBOUNCE_MS);
}

/* The previous hits stay on screen while a new request is in flight (and on
   the periodic refresh), so the list does not flash empty between keystrokes. */
async function runSearch(scope, allowSearchJump = false) {
  const text = searchText(scope);
  const s = state.search[scope];
  if (text === "") return;
  s.seq += 1;
  const mine = s.seq;
  s.timer = null;
  try {
    const found = await getJson(API.search(scope, text));
    if (mine !== s.seq) return;
    if (scope === "chats") {
      const missing = found.hits.filter(hit => !(state.talks || []).some(talk => talk.id === hit.id));
      for (let i = 0; i < missing.length; i += 50) {
        const generation = state.talkListGeneration || 0;
        const rows = await getTalkRows(`${API.talks}?ids=${encodeURIComponent(missing.slice(i, i + 50).map(hit => hit.id).join(","))}`);
        if (mine !== s.seq) return;
        if (generation !== (state.talkListGeneration || 0)) return runSearch(scope, allowSearchJump);
        state.talks = mergeStore("talks", rows, { changed: [], removed: [] });
      }
    }
    s.hits = new Map(found.hits.map((h) => [h.id, h]));
    Object.assign(s, {
      status: "ok", forText: text, total: found.total, truncated: found.truncated,
      unreadable: found.unreadable || 0, error: "",
    });
  } catch (error) {
    if (mine !== s.seq) return;
    Object.assign(s, { status: "error", error: error.message || String(error), hits: new Map(), forText: "" });
  }
  renderSearchScope(scope, allowSearchJump);
}

/* After the list behind a search reloaded: ask again without debouncing. */
function refreshSearch(scope) {
  const s = state.search[scope];
  if (searchText(scope) !== "" && s.status !== "idle" && s.timer === null) runSearch(scope);
}

function searchHit(scope, id) {
  if (searchText(scope) === "") return null;
  return state.search[scope].hits.get(id) || null;
}

/* Fills a card's snippet line; hidden when the row is not a hit. */
function renderSnippet(node, hit) {
  clear(node);
  show(node, Boolean(hit));
  if (!hit) return;
  node.append(el("span", { class: "snippet-field", text: hit.field || "" }));
  for (const part of hit.snippet) {
    node.append(part.hit ? el("mark", { text: part.text }) : document.createTextNode(part.text));
  }
}

/* Hits for runs the list did not load (older than the page window, or in a
   shape the list view cannot read) still get a row: a link and the snippet. */
function renderSearchExtras(loadedRuns) {
  const box = $("runs-search-extra");
  clear(box);
  if (loadedRuns === null) {
    show(box, false);
    return 0;
  }
  /* A hit outside the loaded window is judged by the row the server attached
     to it; one without a row has no state to judge, so it is listed only
     while no filter is narrowing the page. */
  const narrowing = state.runsStateFilter !== "all"
    || !!(state.runsFilter.section || state.runsFilter.repo || state.runsFilter.status);
  const known = new Set(loadedRuns.map((r) => r.id));
  const extra = [...state.search.runs.hits.values()].filter((h) => !known.has(h.id)
    && (h.run ? passesRunFilters(h.run) : !narrowing));
  show(box, extra.length > 0);
  for (const hit of extra) {
    const snippet = el("p", { class: "card-snippet" });
    renderSnippet(snippet, hit);
    box.append(el("li", { class: "card" },
      el("a", { class: "card-permalink", href: `#/runs/${encodeURIComponent(hit.id)}`, text: hit.id }),
      snippet));
  }
  return extra.length;
}

/* One sentence under the box saying what the search is doing. `shown` is how
   many rows survived the page's other filters. Returns the sentence's kind so
   the caller can decide what an empty list means. */
function renderSearchStatus(scope, node, noun, shown) {
  const s = state.search[scope];
  const text = searchText(scope);
  show(node, text !== "");
  node.classList.toggle("search-error", s.status === "error");
  if (text === "") return "idle";
  const q = `“${text}”`;
  let line;
  let kind = s.status;
  if (s.status === "error") {
    line = `Search failed: ${s.error}`;
  } else if (s.status !== "ok") {
    line = "Searching…";
  } else if (s.total === 0) {
    line = `No ${noun} match ${q}.`;
  } else {
    line = `${s.total} ${s.total === 1 ? noun.replace(/s$/, "") + " matches" : noun + " match"} ${q}`;
    if (s.truncated) line += ` (first ${s.hits.size} listed)`;
    if (shown < s.hits.size) line += `; ${s.hits.size - shown} hidden by the other filters or not loaded`;
    line += ".";
  }
  if (s.status === "ok" && s.unreadable > 0) {
    const item = noun.replace(/s$/, "");
    line += ` ${plural(s.unreadable, item, noun)} could not be read and were not searched.`;
  }
  setText(node, line);
  return kind;
}

function wireSearchBox(scope, input, clearBtn, onChange) {
  input.addEventListener("input", () => onChange(input.value));
  clearBtn.addEventListener("click", () => {
    input.value = "";
    onChange("");
    input.focus({ preventScroll: true });
  });
}

/* ---- queue: id search --------------------------------------------------- *
 * Mirrors the one prefix rule shared by `Queue::resolve_id` (the CLI's
 * `magi task show <prefix>`) and `web::pick`: a leading match on the id the
 * loop mints in full, or a trailing match on the short form every report
 * prints (see shortId). Case-insensitive since a phone keyboard capitalizes
 * on autocomplete more readily than a terminal does. */
function matchesTaskId(id, query) {
  const idLower = String(id).toLowerCase();
  return idLower.startsWith(query) || idLower.endsWith(query);
}

function setQueueSearch(value) {
  state.queueSearch = value;
  if (value.trim() === "") state.queueSearchJump = null;
  scheduleSearch("tasks");
  renderQueue(true);
}

function setTalksSearch(value) {
  state.talksSearch = value;
  scheduleSearch("chats");
  renderTalks();
}

function setTalksOwnerOnly(enabled) {
  const next = Boolean(enabled);
  if (state.talksOwnerOnly === next) return;
  state.talksOwnerOnly = next;
  renderTalks();
  showOlderTalks();
  if (next && (talksNext || storeReads.has("talks"))) loadTalks();
  announce(next ? "Showing conversations that need you only." : "Showing all conversations.");
}

function setTalksUnreadOnly(enabled) {
  const next = Boolean(enabled);
  if (state.talksUnreadOnly === next) return;
  state.talksUnreadOnly = next;
  renderTalks();
  showOlderTalks();
  announce(next ? "Showing unread conversations only." : "Showing all conversations.");
}

function setRunsSearch(value) {
  state.runsSearch = value;
  scheduleSearch("runs");
  renderRuns();
}

/* Search results are a flat list rather than the sectioned view below: a
   section that starts collapsed (Held, Done) would otherwise hide the very
   card the operator typed an id to find. */
function renderQueueSearch(tasks, query, allowSearchJump = false, allTasks = tasks) {
  const results = $("queue-search-results");
  const matches = [...groupQueueBySection(tasks.filter((t) =>
    state.search.tasks.hits.has(t.id) || matchesTaskId(t.id, query))).values()].flat();
  const hiddenByFilters = allTasks.filter((t) => state.search.tasks.hits.has(t.id) || matchesTaskId(t.id, query)).length
    - matches.length;

  /* "Nothing matches" is only said once the search has actually answered; a
     request still in flight or a failed one is its own sentence, never zero. */
  const kind = renderSearchStatus("tasks", $("queue-search-status"), "tasks", matches.length);
  show(results, matches.length > 0 && kind !== "error");
  show($("queue-search-empty"), false);
  show($("queue-filter-empty"), kind === "ok" && matches.length === 0 && hiddenByFilters > 0);
  if (kind === "error") {
    syncList(results, [], (t) => t.id, createTaskCard, updateTaskCard);
    return;
  }

  syncList(results, matches, (t) => t.id, createTaskCard, updateTaskCard);
  /* A single hit is exactly the case a prefix/suffix search exists for -
     jump straight to it rather than making the operator scroll a one-item
     list. Two or more stay a list to choose from, same as the CLI's own
     "matches N tasks" refusal, just rendered instead of erroring.

     Only input and its debounced reply may jump. SSE revisions and health
     polls may introduce or replace a unique hit without moving the view.
     The jump key also avoids repeating an immediate id-match jump when
     the full-text reply arrives. */
  if (allowSearchJump && matches.length === 1) {
    const jumpKey = `${query}\0${matches[0].id}`;
    if (state.queueSearchJump !== jumpKey) {
      state.queueSearchJump = jumpKey;
      scrollToSearchHit(results.firstElementChild);
    }
  }
}

/* Same sticky-header offset math as scrollToLastTurn, applied to a single
   card instead of a chat transcript's last turn. */
function scrollToSearchHit(row) {
  if (!row) return;
  const header = document.querySelector(".top");
  const gap = header ? Math.ceil(header.getBoundingClientRect().height) + 4 : 0;
  row.style.scrollMarginTop = `${gap}px`;
  const motion = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  row.scrollIntoView({ behavior: motion ? "auto" : "smooth", block: "start" });
  /* Restarts the animation even if this exact card was already flashed a
     keystroke ago. */
  row.classList.remove("card-hit");
  void row.offsetWidth;
  row.classList.add("card-hit");
}

/* ---- stats dashboard ---------------------------------------------------
 * Reuses exactly what /api/stats hands back - the same aggregation
 * `magi stats` prints from - and draws it with plain <div>s the way
 * .phases already does elsewhere in this file. No canvas, no
 * charting library, nothing that needs a build step. */
function renderStats() {
  const s = state.stats;
  if (s === null) {
    setText($("stats-count"), "Loading…");
    return;
  }
  const t = s.totals;
  const noRuns = t.runs === 0 && s.runs_unreadable === 0;

  setText($("stats-count"), noRuns
    ? "Nothing has run yet"
    : [
        `${plural(t.runs, "run", "runs")} recorded`,
        s.runs_unreadable ? `${plural(s.runs_unreadable, "run", "runs")} unreadable` : null,
      ].filter(Boolean).join(" · "));

  const dismissed = loadUnreadableDismissed();
  if (dismissed !== null && dismissed !== s.runs_unreadable) saveUnreadableDismissed(0);
  show($("stats-unreadable-banner"), s.runs_unreadable > 0 && s.runs_unreadable !== dismissed);
  if (s.runs_unreadable > 0) {
    setText(
      $("stats-unreadable-text"),
      `${plural(s.runs_unreadable, "run", "runs")} on disk could not be read by this build ` +
      `and ${s.runs_unreadable === 1 ? "is" : "are"} not counted in the numbers below.`,
    );
  }

  renderStatsRepoSelector(s.repos, s.repo);
  show($("stats-queue-scope-note"), !!s.repo);

  /* Outside stats-runs-section on purpose: the note must survive a state in
     which every row was hidden. */
  const hidden = s.retired_hidden || [];
  $("stats-all").checked = state.statsAll;
  $("stats-all").onchange = (e) => toggleStatsAll(e.target.checked);
  show($("stats-retired-note"), hidden.length > 0);
  if (hidden.length > 0) {
    setText(
      $("stats-retired-note"),
      `${plural(hidden.length, "retired agent", "retired agents")} hidden: ${hidden.join(", ")}`,
    );
  }

  /* Run history reveals its own panels. The independent queue panel is
     already visible even when this slower response has not arrived. */
  show($("stats-body"), true);
  show($("stats-empty"), noRuns);
  show($("stats-runs-section"), !noRuns);

  if (!noRuns) {
    renderStatsTiles(t);
    renderStatsVerdictBar(t);
    renderStatsDaily(s.daily);
    renderStatsAgents(s.agents);
    renderStatsReviewers(s.reviewers);
    renderStatsAdvisors(s.advisors);
    renderStatsBumps(s.release_bumps);
  }
  renderStatsQueue(s.queue);
}

/* Hidden entirely when at most one repository has runs recorded - a
   selector with a single choice is noise. Rebuilt from scratch on every
   render rather than diffed: the list changes rarely and is always short. */
function renderStatsRepoSelector(repos, selected) {
  const root = $("stats-repo");
  show(root, repos.length > 1);
  if (repos.length <= 1) return;

  clear(root);
  root.append(el("option", { value: "", text: "All repositories" }));
  for (const r of repos) {
    root.append(el("option", {
      value: r.repo,
      text: `${r.name} (${plural(r.runs, "run", "runs")})`,
      selected: r.repo === selected ? true : null,
    }));
  }
  root.onchange = () => selectStatsRepo(root.value);
}

/* `activate`, when given, turns the tile into a real <button> - not a div
   with an onclick, so it is reachable by keyboard and announced as a button
   by a screen reader - carrying its own aria-label rather than relying on
   the value/label text nodes alone, since "3 · MERGED" read literally is not
   a sentence. A tile with no `activate` (Completion, the bump/agent/reviewer
   panels) stays the plain, inert div it always was. */
function statsTile(label, value, tone, activate) {
  const kids = [
    el("span", { class: "stats-tile-value", text: String(value) }),
    el("span", { class: "stats-tile-label", text: label }),
  ];
  if (!activate) {
    return el("div", { class: "stats-tile", "data-tone": tone || null }, ...kids);
  }
  return el(
    "button",
    {
      class: "stats-tile",
      type: "button",
      "data-tone": tone || null,
      "data-verdict": activate.verdict || null,
      "aria-label": activate.ariaLabel,
      onclick: activate.onClick,
    },
    ...kids,
  );
}

/* A RateView (`{ pct, denominator }`) or null - the server's way of telling
   "computed as 0%" apart from "no data to compute it from". Both render as
   an em dash here rather than "0%", since a rate with nothing behind it is
   not a fact about performance. */
function statsPct(rate) {
  return rate ? `${Math.round(rate.pct)}%` : "—";
}

/* Every tile but Completion names an exact RunStatus and jumps to the Runs
   view narrowed to it (see openRunsFiltered); Completion is a rate, not a
   bucket of runs, so there is nothing for it to navigate to and it stays a
   plain tile. */
function renderStatsTiles(t) {
  const root = $("stats-kpis");
  clear(root);
  const statusTile = (label, value, status) => statsTile(label, value, null, {
    verdict: status,
    onClick: () => openRunsFiltered(status),
    ariaLabel: `Show ${value} ${label.toLowerCase()} runs`,
  });
  root.append(
    statsTile("Total runs", t.runs, null, {
      onClick: () => openRunsFiltered(null),
      ariaLabel: `Show all ${t.runs} runs`,
    }),
    statusTile("Merged", t.merged, "merged"),
    statusTile("Ready", t.ready, "ready"),
    statusTile("Blocked", t.blocked, "blocked"),
    statusTile("Stalled", t.stalled, "stalled"),
    statsTile("Completion", statsPct(t.completion_rate), "teal"),
  );
}

/* One fixed colour per RunStatus bucket (--verdict-<key> in app.css, picked
   up through data-verdict), shared by the donut, its legend and the KPI
   tiles. `blocked` and `stalled` are deliberately different colours now: see
   RunStatus::Stalled's own doc for why a stall must never read as decided. */
const STATS_VERDICT_BUCKETS = [
  { key: "merged", label: "Merged", statuses: ["merged"] },
  { key: "ready", label: "Ready", statuses: ["ready"] },
  { key: "in_progress", label: "In flight", statuses: ["prep", "implementing", "judging", "deliberating", "voting", "reviewing", "gating", "landing"] },
  { key: "blocked", label: "Blocked", statuses: ["blocked"] },
  { key: "stalled", label: "Stalled", statuses: ["stalled"] },
  { key: "failed", label: "Failed", statuses: ["failed"] },
  { key: "verified_noop", label: "Verified no-op", statuses: ["verified_noop"] },
  { key: "superseded", label: "Superseded", statuses: ["superseded", "already_in_base"] },
];

/* Pure: degrees per slice for `counts` (zeros are dropped, so the result
   holds one entry per non-zero count, in order). Each gets at least `minDeg`
   so a 4-of-300 slice stays visible; slices pinned at the minimum are taken
   out and the rest share what is left in proportion to their counts, so the
   total stays 360. */
function statsDonutArcs(counts, minDeg) {
  const items = counts.map((count, index) => ({ count, index })).filter((x) => x.count > 0);
  const total = items.reduce((n, x) => n + x.count, 0);
  if (total === 0) return [];
  const min = Math.min(minDeg, 360 / items.length);
  const pinned = new Set();
  for (;;) {
    const free = items.filter((x) => !pinned.has(x));
    const freeCount = free.reduce((n, x) => n + x.count, 0);
    const room = 360 - min * pinned.size;
    const next = free.filter((x) => (room * x.count) / freeCount < min);
    if (next.length === 0) {
      return items.map((x) => ({
        index: x.index,
        deg: pinned.has(x) ? min : (room * x.count) / freeCount,
      }));
    }
    next.forEach((x) => pinned.add(x));
  }
}

const STATS_DONUT_MIN_DEG = 6;

function renderStatsVerdictBar(t) {
  const root = $("stats-verdict-donut");
  clear(root);
  const counts = STATS_VERDICT_BUCKETS.map((b) => t[b.key] || 0);
  const runs = t.runs || 0;
  const pctOf = (n) => (runs ? ((100 * n) / runs).toFixed(1) : "0.0");
  const R = 64, C = 90;
  const arcs = statsDonutArcs(counts, STATS_DONUT_MIN_DEG);
  const point = (deg) => {
    const a = ((deg - 90) * Math.PI) / 180;
    return [C + R * Math.cos(a), C + R * Math.sin(a)];
  };
  const slices = [svg("circle", { class: "donut-ring", cx: C, cy: C, r: R })];
  let at = 0;
  for (const arc of arcs) {
    const bucket = STATS_VERDICT_BUCKETS[arc.index];
    const n = counts[arc.index];
    const props = {
      class: "donut-slice", "data-verdict": bucket.key, "data-press": "",
    };
    let node;
    if (arc.deg >= 359.99) {
      node = svg("circle", { ...props, cx: C, cy: C, r: R });
    } else {
      const [x0, y0] = point(at);
      const [x1, y1] = point(at + arc.deg);
      node = svg("path", {
        ...props,
        d: `M ${x0.toFixed(2)} ${y0.toFixed(2)} A ${R} ${R} 0 ${arc.deg > 180 ? 1 : 0} 1 ${x1.toFixed(2)} ${y1.toFixed(2)}`,
      });
    }
    node.append(svg("title", { text: `${bucket.label}: ${n} (${pctOf(n)}%)` }));
    node.addEventListener("click", () => openRunsFiltered(bucket.key));
    slices.push(node);
    at += arc.deg;
  }
  const chart = svg(
    "svg",
    { class: "verdict-donut-svg", viewBox: "0 0 180 180", "aria-hidden": "true" },
    ...slices,
    svg("text", { class: "donut-total", x: C, y: C + 6, text: String(runs) }),
    svg("text", { class: "donut-total-label", x: C, y: C + 24, text: "runs" }),
  );
  const legend = el("ul", { class: "verdict-legend" });
  STATS_VERDICT_BUCKETS.forEach((bucket, i) => {
    const n = counts[i];
    legend.append(el("li", {}, el(
      "button",
      {
        class: "verdict-legend-row", type: "button", "data-verdict": bucket.key,
        "data-zero": n ? null : true,
        "aria-label": `Show ${n} ${bucket.label.toLowerCase()} runs (${pctOf(n)}%)`,
        onclick: () => openRunsFiltered(bucket.key),
      },
      el("span", { class: "verdict-legend-dot" }),
      el("span", { class: "verdict-legend-name", text: bucket.label }),
      el("span", { class: "verdict-legend-count", text: String(n) }),
      el("span", { class: "verdict-legend-pct", text: `${pctOf(n)}%` }),
    )));
  });
  root.append(chart, legend);
  const widened = arcs.some((a) => a.deg === Math.min(STATS_DONUT_MIN_DEG, 360 / arcs.length)
    && (counts[a.index] / (runs || 1)) * 360 < a.deg - 0.01);
  show($("stats-verdict-note"), widened);
}

/* Runs-per-day chart. `daily` comes from /api/stats as server-local dates
   ("YYYY-MM-DD", oldest first); they are labelled as given and never
   re-parsed into a Date, which would shift them by the browser's offset.

   Pure: geometry for a w x h plot. Stacked bars (merged, ready, other from the
   bottom) scaled to a rounded-up y max, plus the completion-rate line on a
   0-100% scale, split into separate runs wherever a day has no runs. A
   non-zero segment keeps at least 2px so a lone run stays visible. */
function statsDailyPlan(daily, w, h) {
  const n = daily.length;
  const peak = Math.max(1, ...daily.map((d) => d.runs));
  const step = peak <= 4 ? 1 : peak <= 10 ? 2 : peak <= 20 ? 5 : 10;
  const max = Math.ceil(peak / step) * step;
  const colW = n ? w / n : w;
  const barW = Math.max(2, colW * 0.7);
  const bars = daily.map((d, i) => {
    const x = i * colW + (colW - barW) / 2;
    let y = h;
    const segs = [];
    for (const key of ["merged", "ready", "other"]) {
      const count = d[key] || 0;
      if (!count) continue;
      const sh = Math.max(2, (count / max) * h);
      y -= sh;
      segs.push({ key, y, h: sh });
    }
    return { x, w: barW, segs };
  });
  const lines = [];
  let run = [];
  daily.forEach((d, i) => {
    if (!d.completion_rate) {
      if (run.length) lines.push(run);
      run = [];
      return;
    }
    run.push([i * colW + colW / 2, h - (d.completion_rate.pct / 100) * h]);
  });
  if (run.length) lines.push(run);
  return { max, step, colW, bars, lines };
}

function statsDailyReadout(d) {
  const [, mm, dd] = d.date.split("-");
  const rate = d.completion_rate ? `${Math.round(d.completion_rate.pct)}% of ${d.runs}` : "no runs";
  return `${mm}/${dd} · ${plural(d.runs, "run", "runs")} · merged ${d.merged} · ready ${d.ready} · other ${d.other} · ${rate}`;
}

function renderStatsDaily(daily) {
  const chart = $("stats-daily-chart");
  const readout = $("stats-daily-readout");
  clear(chart);
  const days = (daily || []).filter((d) => d.runs > 0).length;
  if (days < 2) {
    setText(readout, "");
    chart.append(el("p", { class: "empty", text: "Not enough history yet — runs on at least 2 days are needed." }));
    return;
  }
  const W = 300, H = 110, PAD_B = 16, PAD_R = 26;
  const plot = W - PAD_R;
  const plan = statsDailyPlan(daily, plot, H);
  let selected = daily.reduce((last, d, i) => (d.runs > 0 ? i : last), 0);
  const cursor = svg("rect", { class: "daily-cursor", y: 0, width: plan.colW, height: H });
  const bars = plan.bars.flatMap((b) => b.segs.map((s) =>
    svg("rect", { class: "daily-seg", "data-s": s.key, x: b.x.toFixed(2), y: s.y.toFixed(2), width: b.w.toFixed(2), height: s.h.toFixed(2) })));
  const lines = plan.lines.map((pts) => pts.length === 1
    ? svg("circle", { class: "daily-dot", cx: pts[0][0].toFixed(2), cy: pts[0][1].toFixed(2), r: 1.8 })
    : svg("polyline", { class: "daily-line", points: pts.map((p) => `${p[0].toFixed(2)},${p[1].toFixed(2)}`).join(" ") }));
  const labelEvery = Math.ceil(daily.length / 6);
  const labels = daily.map((d, i) => (i % labelEvery === 0 || i === daily.length - 1)
    ? svg("text", { class: "daily-axis", x: (i * plan.colW + plan.colW / 2).toFixed(2), y: H + 11, "text-anchor": "middle", text: d.date.slice(5).replace("-", "/") })
    : null);
  const chartSvg = svg(
    "svg",
    { class: "stats-daily-svg", viewBox: `0 0 ${W} ${H + PAD_B}`, tabindex: "0", role: "img",
      "aria-label": "Runs per day over the last 30 days. Use the left and right arrow keys to read each day." },
    svg("line", { class: "daily-base", x1: 0, y1: H, x2: plot, y2: H }),
    cursor, ...bars, ...lines, ...labels,
    svg("text", { class: "daily-axis", x: plot + 3, y: 8, text: "100%" }),
    svg("text", { class: "daily-axis", x: plot + 3, y: H, text: "0%" }),
    svg("text", { class: "daily-axis", x: plot - 2, y: 8, "text-anchor": "end", text: String(plan.max) }),
  );
  const select = (i) => {
    selected = Math.max(0, Math.min(daily.length - 1, i));
    cursor.setAttribute("x", (selected * plan.colW).toFixed(2));
    setText(readout, statsDailyReadout(daily[selected]));
  };
  const pick = (ev) => {
    const box = chartSvg.getBoundingClientRect();
    if (!box.width) return;
    const x = ((ev.clientX - box.left) / box.width) * W;
    select(Math.floor(x / plan.colW));
  };
  chartSvg.addEventListener("pointermove", pick);
  chartSvg.addEventListener("pointerdown", pick);
  chartSvg.addEventListener("keydown", (ev) => {
    if (ev.key !== "ArrowLeft" && ev.key !== "ArrowRight") return;
    ev.preventDefault();
    select(selected + (ev.key === "ArrowLeft" ? -1 : 1));
  });
  const legend = el("p", { class: "stats-daily-legend" },
    el("span", { "data-s": "merged", text: "merged" }),
    el("span", { "data-s": "ready", text: "ready" }),
    el("span", { "data-s": "other", text: "other" }),
    el("span", { "data-s": "rate", text: "completion rate (right axis)" }),
  );
  chart.append(chartSvg, legend);
  select(selected);
}

/* A rate over fewer than this many samples swings by 30 points or more on a
   single outcome, so such a row is drawn dimmed and sorted below the rest. */
const STATS_LOW_N = 10;

/* A colour keyed by the agent id (FNV-1a over its UTF-16 units), never by row
   position, so one agent keeps one colour in every section of the page. */
function statsAgentTone(id) {
  let h = 0x811c9dc5;
  for (const c of String(id)) {
    for (let i = 0; i < c.length; i++) {
      h ^= c.charCodeAt(i);
      h = Math.imul(h, 0x01000193) >>> 0;
    }
  }
  return candTone(h % 5);
}

/* Pure: sorts a copy of `rows` (tier - enough samples, low n, no rate - then
   rate descending, denominator descending, agent id) and gives each row its
   tier and bar width. The widest bar is scaled against the best row with
   enough samples, so a lucky 1/1 does not shrink the rows that mean something;
   only when no row has enough samples do all rows set the scale. */
function statsBarPlan(rows) {
  const tierOf = (r) => !r.rate || r.rate.denominator === 0 ? 2
    : r.rate.denominator < STATS_LOW_N ? 1 : 0;
  const planned = rows.map((row) => ({ row, tier: tierOf(row) }));
  const pct = (p) => p.row.rate ? p.row.rate.pct : 0;
  planned.sort((x, y) => x.tier - y.tier
    || pct(y) - pct(x)
    || (y.row.rate ? y.row.rate.denominator : 0) - (x.row.rate ? x.row.rate.denominator : 0)
    || (x.row.agent < y.row.agent ? -1 : x.row.agent > y.row.agent ? 1 : 0));
  const sure = planned.filter((p) => p.tier === 0);
  const scale = Math.max(...(sure.length ? sure : planned.filter((p) => p.tier === 1)).map(pct), 1);
  for (const p of planned) {
    p.width = p.tier === 2 ? 0 : Math.min(100, (100 * pct(p)) / scale);
  }
  return planned;
}

/* Shared by the agent win-rate bars, the reviewer precision bars and the
   advisor reflection bars: a name, a fraction, a percentage with its
   denominator, and a track filled relative to the best well-sampled row. */
function statsBarRows(root, rows) {
  clear(root);
  for (const { row, tier, width } of statsBarPlan(rows)) {
    const name = el("span", { class: "bar-row-name", text: row.agent });
    if (tier === 1) name.append(el("span", { class: "bar-row-tag", text: "low n" }));
    const value = el("span", { class: "bar-row-value", text: `${row.fraction} · ${statsPct(row.rate)}` });
    const n = row.rate ? row.rate.denominator : 0;
    value.append(el("span", { class: "bar-row-n", text: tier === 2 ? "n=0" : `n=${n}` }));
    const item = el("div", { class: "bar-row" }, el("div", { class: "bar-row-head" }, name, value));
    if (tier === 1) setAttr(item, "data-low-n", "");
    if (tier !== 2) {
      item.append(el(
        "div",
        { class: "bar-track" },
        el("div", { class: "bar-fill", style: `width: ${width.toFixed(1)}%; background: ${statsAgentTone(row.agent)}` }),
      ));
    }
    root.append(item);
  }
}

function renderStatsAgents(agents) {
  const compRows = (agents || [])
    .filter((a) => a.competitive_entered > 0)
    .map((a) => ({
      agent: a.agent,
      fraction: `${a.competitive_wins}/${a.competitive_entered} won`,
      rate: a.competitive_win_rate,
    }));
  show($("stats-agents-panel"), compRows.length > 0);
  if (compRows.length > 0) {
    statsBarRows($("stats-agents-bars"), compRows);
  }

  const soloRows = (agents || [])
    .filter((a) => a.solo_entered > 0)
    .map((a) => ({
      agent: a.agent,
      fraction: `${a.solo_adopted}/${a.solo_entered} adopted`,
      rate: a.solo_adoption_rate,
    }));
  show($("stats-solo-panel"), soloRows.length > 0);
  if (soloRows.length > 0) {
    statsBarRows($("stats-solo-bars"), soloRows);
  }
}

function renderStatsReviewers(reviewers) {
  show($("stats-reviewers-panel"), reviewers.length > 0);
  if (reviewers.length === 0) return;
  statsBarRows($("stats-reviewers-bars"), reviewers.map((r) => ({
    agent: r.agent,
    fraction: `${r.adopted}/${r.submitted} adopted`,
    rate: r.precision,
  })));
  renderStatsReviewerScatter(reviewers);
}

const STATS_SCATTER = { w: 360, h: 230, l: 42, r: 12, t: 12, b: 36, gap: 11 };

/* Wilson 95% interval of a/s, as fractions. */
function statsWilson(a, s) {
  const z = 1.96, p = a / s, d = 1 + (z * z) / s;
  const mid = (p + (z * z) / (2 * s)) / d;
  const half = (z * Math.sqrt((p * (1 - p)) / s + (z * z) / (4 * s * s))) / d;
  return [Math.max(0, mid - half), Math.min(1, mid + half)];
}

/* Pure: reviewers with `submitted > 0` as dots - x log10(submitted), y the
   adoption rate - plus each dot's Wilson interval and a label position pushed
   apart vertically. null when fewer than two reviewers have data. */
function statsScatterPlan(reviewers) {
  const rows = reviewers.filter((r) => r.submitted > 0);
  if (rows.length < 2) return null;
  const g = STATS_SCATTER;
  const pw = g.w - g.l - g.r, ph = g.h - g.t - g.b;
  const maxS = Math.max(...rows.map((r) => r.submitted));
  const decades = Math.max(1, Math.ceil(Math.log10(maxS)));
  const X = (n) => g.l + (Math.log10(n) / decades) * pw;
  const Y = (f) => g.t + (1 - f) * ph;
  const ticks = [];
  for (let i = 0; i <= decades; i++) ticks.push({ n: 10 ** i, x: X(10 ** i) });
  const dots = rows.map((r) => {
    const [lo, hi] = statsWilson(r.adopted, r.submitted);
    const flip = X(r.submitted) > g.l + pw * 0.6;
    return {
      agent: r.agent, submitted: r.submitted, adopted: r.adopted,
      pct: (100 * r.adopted) / r.submitted,
      x: X(r.submitted), y: Y(r.adopted / r.submitted),
      yLo: Y(lo), yHi: Y(hi), low: r.submitted < STATS_LOW_N,
      flip, labelX: X(r.submitted) + (flip ? -7 : 7), labelY: 0,
    };
  });
  /* Labels: top to bottom, each at least `gap` below the previous one. */
  const byY = [...dots].sort((p, q) => p.y - q.y || (p.agent < q.agent ? -1 : 1));
  let prev = -Infinity;
  for (const d of byY) {
    d.labelY = Math.max(d.y + 3, prev + g.gap);
    prev = d.labelY;
  }
  return { w: g.w, h: g.h, l: g.l, r: g.w - g.r, t: g.t, b: g.t + ph, ticks, dots };
}

function renderStatsReviewerScatter(reviewers) {
  const root = $("stats-reviewers-scatter");
  clear(root);
  const plan = statsScatterPlan(reviewers);
  show(root, plan !== null);
  if (!plan) return;
  const axis = { stroke: "var(--line-2)", "stroke-width": 1 };
  const kids = [];
  for (const [f, label] of [[0, "0%"], [0.5, "50%"], [1, "100%"]]) {
    const y = plan.t + (1 - f) * (plan.b - plan.t);
    kids.push(
      svg("line", { class: "scatter-grid", x1: plan.l, x2: plan.r, y1: y, y2: y, ...axis }),
      svg("text", { class: "scatter-tick", x: plan.l - 5, y: y + 3, "text-anchor": "end", text: label }),
    );
  }
  for (const t of plan.ticks) {
    kids.push(
      svg("line", { class: "scatter-grid", x1: t.x, x2: t.x, y1: plan.t, y2: plan.b, ...axis }),
      svg("text", { class: "scatter-tick", x: t.x, y: plan.b + 13, "text-anchor": "middle", text: String(t.n) }),
    );
  }
  kids.push(
    svg("text", { class: "scatter-axis", x: (plan.l + plan.r) / 2, y: plan.h - 4, "text-anchor": "middle", text: "findings submitted (log)" }),
    svg("text", { class: "scatter-axis", x: 10, y: (plan.t + plan.b) / 2, "text-anchor": "middle", transform: `rotate(-90 10 ${(plan.t + plan.b) / 2})`, text: "adoption rate" }),
  );
  for (const d of plan.dots) {
    const tone = statsAgentTone(d.agent);
    const tip = `${d.agent}: ${d.adopted}/${d.submitted} adopted (${d.pct.toFixed(0)}%)${d.low ? " - low n" : ""}`;
    kids.push(svg(
      "g", { class: "scatter-dot", "data-agent": d.agent },
      svg("title", { text: tip }),
      svg("line", { class: "scatter-whisker", x1: d.x, x2: d.x, y1: d.yHi, y2: d.yLo, stroke: tone }),
      svg("circle", {
        cx: d.x, cy: d.y, r: 4.5, stroke: tone, "stroke-width": 2,
        fill: d.low ? "var(--sunk)" : tone, "data-low-n": d.low ? "" : null,
      }),
      svg("text", { class: "scatter-label", x: d.labelX, y: d.labelY, "text-anchor": d.flip ? "end" : "start", text: d.agent }),
    ));
  }
  const svgNode = svg("svg", { viewBox: `0 0 ${plan.w} ${plan.h}`, class: "scatter-svg", "aria-hidden": "true" }, kids);
  root.append(svgNode);
  setAttr(root, "aria-label", `Review precision by findings submitted: ${plan.dots
    .map((d) => `${d.agent} ${d.adopted}/${d.submitted} (${d.pct.toFixed(0)}%)`).join(", ")}`);
}

/* A non-zero share narrower than this is drawn at this width, so a faint or
   no-proposal part stays visible next to a 98% strong one. */
const STATS_SEG_MIN = 4;

/* Pure: each advisor's seats split into strong / faint / no proposal. A part
   with no seats gets no segment; a non-zero part gets at least STATS_SEG_MIN
   percent, the excess taken from the largest part so the widths sum to 100.
   `pct` is the true share, `width` the drawn one. Same order as statsBarPlan. */
function statsReflectionPlan(advisors) {
  const kinds = [["strong", "strong"], ["faint", "faint"], ["absent", "no proposal"]];
  const rows = advisors.map((a) => {
    const parts = kinds.map(([key, label]) => {
      const count = a[key] || 0;
      const pct = a.seated > 0 ? (100 * count) / a.seated : 0;
      return { key, label, count, pct, width: count > 0 ? Math.max(pct, STATS_SEG_MIN) : 0 };
    });
    const over = parts.reduce((t, p) => t + p.width, 0) - 100;
    if (over > 0) {
      const big = parts.reduce((m, p) => (p.width > m.width ? p : m), parts[0]);
      big.width -= over;
    }
    const tier = a.seated === 0 ? 2 : a.seated < STATS_LOW_N ? 1 : 0;
    return { row: a, tier, parts };
  });
  const rate = (r) => (r.row.reflection_rate ? r.row.reflection_rate.pct : 0);
  rows.sort((x, y) => x.tier - y.tier
    || rate(y) - rate(x)
    || y.row.seated - x.row.seated
    || (x.row.agent < y.row.agent ? -1 : x.row.agent > y.row.agent ? 1 : 0));
  return rows;
}

function statsReflectionRows(root, advisors) {
  clear(root);
  for (const { row, tier, parts } of statsReflectionPlan(advisors)) {
    const name = el("span", { class: "bar-row-name", text: row.agent });
    if (tier === 1) name.append(el("span", { class: "bar-row-tag", text: "low n" }));
    const value = el("span", {
      class: "bar-row-value refl-value",
      text: `${row.strong}/${row.proposed} strong`,
    });
    value.append(el("span", { class: "bar-row-n", text: `n=${row.seated}` }));
    const item = el("div", { class: "bar-row" }, el("div", { class: "bar-row-head" }, name, value));
    if (tier === 1) setAttr(item, "data-low-n", "");
    if (tier !== 2) {
      const summary = parts.map((p) => `${p.label} ${p.count}/${row.seated} (${p.pct.toFixed(1)}%)`).join(", ");
      const track = el("div", { class: "refl-track", role: "img", "aria-label": summary });
      for (const p of parts) {
        if (p.count === 0) continue;
        track.append(el("div", {
          class: `refl-seg refl-${p.key}`,
          style: `flex: 0 0 ${p.width.toFixed(2)}%`,
          title: `${p.label} ${p.count}/${row.seated} (${p.pct.toFixed(1)}%)`,
        }));
      }
      item.append(track);
    }
    root.append(item);
  }
}

function renderStatsAdvisors(advisors) {
  show($("stats-advisors-panel"), advisors.length > 0);
  if (advisors.length === 0) return;
  statsReflectionRows($("stats-advisors-bars"), advisors);
}

/* Hidden entirely when `merged` is zero - a home with nothing merged yet has
   no coverage to report at all. Once at least one run has merged, the panel
   stays visible even if `recorded` is zero: "0 of N merged runs recorded a
   bump" is itself the fact this panel exists to show, and hiding it would
   make a repository that never wired up the release-bump step look the same
   as one this dashboard simply hasn't loaded data for yet. */
function renderStatsBumps(b) {
  show($("stats-bumps-panel"), b.merged > 0);
  if (b.merged === 0) return;
  const root = $("stats-bumps-tiles");
  clear(root);
  root.append(
    statsTile("Recorded", `${b.recorded}/${b.merged}`, "blue"),
    statsTile("Coverage", statsPct(b.coverage_rate), "blue"),
    statsTile("PR opened", b.pr_opened, "blue"),
    statsTile("Automerge enabled", b.automerge_enabled, "teal"),
    statsTile("Merged directly", b.merged_directly, "teal"),
    statsTile("Clean", b.clean, "gold"),
    statsTile("Needs a human", b.needs_attention, "rust"),
    statsTile("Attention rate", statsPct(b.attention_rate), "rust"),
  );
}

/* Every tile names a QUEUE_SECTIONS key and jumps to the Backlog with that
   section expanded and scrolled into view (see openQueueSectionFocus).
   Queued and Failed both land on "upnext" - the same section queueSection()
   itself puts them in, since a card's own chip already tells them apart. */
function renderStatsQueue(q) {
  if (!q) return; // Run-only refreshes retain independently loaded queue counts.
  const root = $("stats-queue-tiles");
  const signature = JSON.stringify(q);
  if (root.dataset.counts === signature) return;
  root.dataset.counts = signature;
  clear(root);
  const sectionTile = (label, value, tone, sectionKey) => statsTile(label, value, tone, {
    onClick: () => openQueueSectionFocus(sectionKey),
    ariaLabel: `Show ${value} ${label.toLowerCase()} tasks`,
  });
  root.append(
    sectionTile("Queued", q.queued, "blue", "upnext"),
    sectionTile("Running", q.running, "blue", "running"),
    sectionTile("Done", q.done, "gold", "done"),
    sectionTile("Failed", q.failed, "rust", "upnext"),
    sectionTile("Parked", q.parked || 0, "blue", "upnext"),
    sectionTile("Held", q.held, "rust", "held"),
    sectionTile("Blocked", q.blocked, "rust", "blocked"),
  );
}

function renderQueue(allowSearchJump = false) {
  if (queueDragging || queueSaving) return;
  const sectionsRoot = $("queue-sections");
  const tasks = state.queue;

  if (tasks === null) {
    setText($("queue-count"), "Loading\u2026");
    return;
  }

  const runnable = tasks.filter((t) => {
    const status = t.status_str || t.status;
    return status === "queued" || status === "failed" || status === "parked";
  }).length;
  const held = tasks.filter((t) => (t.status_str || t.status) === "held").length;
  const parts = [`${plural(tasks.length, "task", "tasks")}`];
  if (runnable) parts.push(`${runnable} runnable`);
  if (held) parts.push(`${held} held`);
  setText($("queue-count"), tasks.length === 0 ? "Nothing waiting" : parts.join(", "));

  renderQueueFocusStatus(tasks);
  show($("queue-toolbar"), tasks.length > 0);
  show($("queue-search"), tasks.length > 0);
  syncScopeSelect($("queue-scope-wrap"), $("queue-scope"), buildQueueTree(tasks), state.queueFilter);
  show($("queue-state-chips"), tasks.length > 0);
  syncStateChips($("queue-state-chips"), QUEUE_STATE_FILTERS, state.queueStateFilter, tasks, selectQueueStateFilter);
  show($("queue-empty"), tasks.length === 0);
  const query = state.queueSearch.trim().toLowerCase();
  show($("queue-search-clear"), query !== "");
  const visible = tasks.filter(passesQueueFilters);
  if (query === "") {
    show($("queue-search-results"), false);
    show($("queue-search-empty"), false);
    show($("queue-search-status"), false);
    show($("queue-filter-empty"), tasks.length > 0 && visible.length === 0);
    show(sectionsRoot, true);
    syncQueueSections(sectionsRoot, groupQueueBySection(visible));
  } else {
    show($("queue-filter-empty"), false);
    show(sectionsRoot, false);
    renderQueueSearch(visible, query, allowSearchJump, tasks);
  }
  /* The strip's wording depends on how many tasks are runnable, so it is
     re-rendered from the queue rather than only from health: "off, with two
     tasks waiting" has to appear the moment the second one is filed. */
  renderLoop();
  consumeQueueFocus();
  consumeQueueSectionFocus();
  markSelected();
}

/* Stats-tile navigation into the Backlog: sets which QUEUE_SECTIONS key to
   expand and scroll to (see consumeQueueSectionFocus, revealQueueSection).
   Mirrors openRunsFiltered's own reasoning: applyRoute() only flips which
   view is visible for a plain `#queue` hash (it calls renderQueue() itself
   only for the `#/queue/<id>` task-focus form, see applyRoute's own
   comment), so it is called explicitly here to flip the view synchronously
   even when the hash doesn't change (the Backlog may already be open), and
   renderQueue() is what actually consumes state.queueSectionFocus and
   reveals the section. */
function openQueueSectionFocus(sectionKey) {
  state.queueSectionFocus = sectionKey;
  location.hash = "#queue";
  applyRoute();
  renderQueue();
}

/* Lands on the task named by state.queueFocus, set by applyRoute() from a
   `#/queue/<id>` hash - a Backlog card's permalink or an old bookmark
   (task notifications link to the task page instead). Runs from the tail
   of renderQueue(), which is called from every path that can make the
   target findable: loadQueue() once state.queue has actually loaded, and
   the recursive renderQueue() call below once a stale search from a
   previous visit is cleared. state.queueFocus is deliberately left set
   through that recursive call - clearing it before the search branch ran
   would make the second pass see nothing to jump to and silently drop the
   jump. It is cleared only once jumpToTask() has actually landed: a card that
   is not there yet keeps the focus, so it still gets its one scroll and flash
   if it arrives later over the change stream, and renderQueueFocusStatus()
   says meanwhile that it is not in the Backlog. The focus is dropped when the
   route moves off this task (applyRoute) or no longer names it (above). */
function consumeQueueFocus() {
  const id = state.queueFocus;
  if (!id || state.queue === null) return;
  if (state.route.name !== "queue" || state.route.id !== id) {
    state.queueFocus = null;
    return;
  }
  if (revealQueueTask(id)) {
    renderQueue();
    return;
  }
  if (jumpToTask(id)) state.queueFocus = null;
}

/* Says so when `#/queue/<id>` names a task the loaded Backlog does not hold.
   Deliberately does not claim why (folded, deleted, done and closed all look
   the same from here), and clears itself the moment the card shows up. */
function renderQueueFocusStatus(tasks) {
  const box = $("queue-focus-status");
  if (!box) return;
  const id = state.queueFocus;
  const missing = Boolean(id) && !tasks.some((t) => t.id === id);
  state.queueFocusMissing = missing ? id : null;
  show(box, missing);
  if (!missing) return;
  clear(box);
  box.append(
    `Task ${shortId(id)} is not in the current Backlog. `,
    el("a", { href: "#/queue", text: "Show all" }),
  );
}

/* Mirrors consumeQueueFocus() above for a whole section instead of one task -
   set by openQueueSectionFocus() (a stats queue tile's own navigation) and
   consumed once revealQueueSection() has actually run. Same reasoning
   throughout: the stale-search-clear branch recurses into renderQueue()
   with state.queueSectionFocus deliberately still set, since nulling it
   first would leave the second pass with nothing to reveal; a section that
   is not on the page right now (nothing in it) drops the focus instead of
   retrying forever, the same way jumpToTask() already no-ops on a missing
   card. */
function consumeQueueSectionFocus() {
  const key = state.queueSectionFocus;
  if (!key || state.queue === null) return;
  if (revealQueueSectionFilters(key)) {
    renderQueue();
    return;
  }
  const details = document.querySelector(`#queue-sections details.list-section[data-key="${CSS.escape(key)}"]`);
  state.queueSectionFocus = null;
  if (details) revealQueueSection(details);
}

/* ---- dependency graph --------------------------------------------------- *
 * `Task::blocked_by` can name another task's id or an open question's id -
 * see its doc in `queue.rs` - and the two id spaces look identical. This
 * client has no way to tell them apart except by checking each id against
 * what it actually knows: the tasks already on this page, and (once loaded)
 * the questions from `/api/questions`. An id that resolves to neither is
 * left as a bare, unlinked id rather than drawn as a phantom node with
 * nothing known about it - see `dependencyEdges` below, which applies the
 * same rule to the graph. */
function classifyBlockedBy(blockedBy, tasksById, questionsById) {
  const ids = Array.isArray(blockedBy) ? blockedBy : [];
  const tasks = [];
  const questions = [];
  const unknown = [];
  /* `questionsById === null` means `/api/questions` has not landed yet -
     that must never read the same as "this id resolves to nothing". An id
     that cannot yet be checked against questions is dropped rather than
     called unknown, and the next `loadQuestions()` re-render (see its call
     to `renderQueue()`) gets another chance to classify it correctly. */
  for (const id of ids) {
    const task = tasksById.get(id);
    if (task) { tasks.push(task); continue; }
    if (questionsById === null) continue;
    const question = questionsById.get(id);
    if (question) questions.push(question);
    else unknown.push(id);
  }
  return { tasks, questions, unknown };
}

/* ---- dependencies explorer ---------------------------------------------- *
 * Read-only projection from `GET /api/dependencies` built on the server's
 * `blockers::Inventory`. Vertical-first layout: grouped root blockers with
 * inline expandable downstream work, plus a bidirectional relationship
 * inspector showing explicit upstream prerequisites and downstream dependents.
 * No SVG coordinate layout, no horizontal viewport overflow, no silent drops. */
const DEP_GROUPS = [
  { id: "all", label: "All" },
  { id: "action", label: "Needs attention" },
  { id: "progressing", label: "Progressing" },
  { id: "settling", label: "Settled" },
  { id: "issues", label: "Cycles & issues" },
];

const DEP_BUCKET_META = {
  action: {
    title: "Needs attention",
    sub: "Blocked behind held tasks, open or abandoned questions, cycles, or missing/unavailable references.",
  },
  progressing: {
    title: "Progressing automatically",
    sub: "Waiting on queued, running, retrying, or parked work. No operator action is needed for these blockers.",
  },
  settling: {
    title: "Settled, awaiting reconciliation",
    sub: "Already done or answered; waiting for the scheduler to clear the dependency.",
  },
};

const DEP_STATUS_EXTRA = {
  cycle: { glyph: "\u21bb", tone: "rust" },
  missing: { glyph: "!", tone: "rust" },
  unavailable: { glyph: "?", tone: "rust" },
  ambiguous: { glyph: "?", tone: "rust" },
};

const DEP_INLINE_LIMIT = 24;
const DEP_MAX_INDENT = 3;

const dependenciesState = {
  data: null,
  dataKey: null,
  renderKey: null,
  loaded: false,
  loading: false,
  error: null,
  lastOkAt: null,
  generation: 0,
  controller: null,
  retryTimer: null,
  expandedRoots: new Set(),
  showAllRoots: new Set(),
  trail: [],
  pendingFocusMove: false,
};

function depRouteParams(route = state.route) {
  if (!route || route.name !== "dependencies") {
    return { focus: null, q: "", group: "all", repo: "", comp: "" };
  }
  const group = DEP_GROUPS.some((g) => g.id === route.group) ? route.group : "all";
  return {
    focus: route.id || null,
    q: typeof route.q === "string" ? route.q : "",
    group,
    repo: typeof route.repo === "string" ? route.repo : "",
    comp: typeof route.comp === "string" ? route.comp : "",
  };
}

function buildDependenciesHash(params) {
  const query = new URLSearchParams();
  if (params.focus) query.set("focus", params.focus);
  if (params.q) query.set("q", params.q);
  if (params.group && params.group !== "all") query.set("group", params.group);
  if (params.repo) query.set("repo", params.repo);
  if (params.comp) query.set("comp", params.comp);
  const qs = query.toString();
  return qs ? `#/dependencies?${qs}` : "#/dependencies";
}

function setDependenciesParams(patch, { push = false, moveFocus = false } = {}) {
  const next = { ...depRouteParams(), ...patch };
  const hash = buildDependenciesHash(next);
  dependenciesState.pendingFocusMove = Boolean(moveFocus);
  if (push) {
    if (location.hash === hash) {
      renderDependencies({ force: true });
    } else {
      location.hash = hash;
    }
    return;
  }
  if (location.hash !== hash) {
    try {
      history.replaceState(null, "", hash);
    } catch (_) {
      location.hash = hash;
      return;
    }
  }
  state.route = parseRoute();
  renderDependencies({ force: true });
}

function syncDependenciesToolbar(params = depRouteParams()) {
  const search = $("dependencies-search-input");
  if (search && search.value !== params.q) search.value = params.q;
  show($("dependencies-search-clear"), Boolean(params.q));
  const repoSel = $("dependencies-repo");
  if (repoSel && repoSel.value !== params.repo) repoSel.value = params.repo;
  const compSel = $("dependencies-component");
  if (compSel && compSel.value !== params.comp) compSel.value = params.comp;
}

function recordDependencyTrail(key) {
  const data = dependenciesState.data;
  if (!key || !data) return;
  const nodesByKey = new Map(data.nodes.map((n) => [n.key, n]));
  const rootsByKey = new Map(data.roots.map((r) => [r.key, r]));
  const target = nodesByKey.get(key) || rootsByKey.get(key);
  const short = target ? target.short_id : shortId(key);
  const label = target ? target.title : key;
  const idx = dependenciesState.trail.findIndex((item) => item.key === key);
  if (idx >= 0) {
    dependenciesState.trail = dependenciesState.trail.slice(0, idx + 1);
  } else {
    dependenciesState.trail.push({ key, short, label });
    if (dependenciesState.trail.length > 6) {
      dependenciesState.trail = dependenciesState.trail.slice(-6);
    }
  }
}

function focusDependencyItem(key, { clearTrail = false } = {}) {
  if (!key) {
    dependenciesState.trail = [];
    setDependenciesParams({ focus: null }, { push: true, moveFocus: true });
    return;
  }
  if (clearTrail) dependenciesState.trail = [];
  recordDependencyTrail(key);
  setDependenciesParams({ focus: key }, { push: true, moveFocus: true });
}

async function loadDependencies({ background = false } = {}) {
  clearTimeout(dependenciesState.retryTimer);
  dependenciesState.retryTimer = null;
  const generation = ++dependenciesState.generation;
  if (dependenciesState.controller) dependenciesState.controller.abort();
  const controller = new AbortController();
  dependenciesState.controller = controller;
  dependenciesState.loading = true;
  if (!dependenciesState.loaded) {
    dependenciesState.error = null;
    renderDependencies({ force: true });
  }
  try {
    const result = await getJson(API.dependencies, { signal: controller.signal });
    if (generation !== dependenciesState.generation) return;
    dependenciesState.data = result;
    dependenciesState.dataKey = JSON.stringify({
      complete: result.complete,
      summary: result.summary,
      components: result.components,
      cycles: result.cycles,
      roots: result.roots,
      nodes: result.nodes,
      edges: result.edges,
    });
    dependenciesState.loaded = true;
    dependenciesState.loading = false;
    dependenciesState.error = null;
    dependenciesState.lastOkAt = result.generated_at || new Date().toISOString();
    ok();
    if (state.route.name === "dependencies") renderDependencies();
  } catch (error) {
    if (generation !== dependenciesState.generation || error.name === "AbortError") return;
    dependenciesState.loading = false;
    dependenciesState.error = error.message || "Request failed";
    if (!background) failBackground(`Could not load dependencies: ${dependenciesState.error}`, error);
    if (state.route.name === "dependencies") renderDependencies();
    // Recover even if the failed refresh followed the final change event.
    if (state.route.name === "dependencies") {
      dependenciesState.retryTimer = setTimeout(() => {
        dependenciesState.retryTimer = null;
        if (state.route.name === "dependencies") loadDependencies({ background: true });
      }, 3000);
    }
  }
}

function retryDependencies() {
  loadDependencies();
}

function depStatusTable(kind) {
  if (kind === "question") return { ...QUESTION_STATUS, ...DEP_STATUS_EXTRA };
  return { ...TASK_STATUS, ...DEP_STATUS_EXTRA };
}

function depKindLabel(kind) {
  switch (kind) {
    case "task": return "Task";
    case "question": return "Question";
    case "cycle": return "Cycle";
    case "missing": return "Missing ref";
    case "unavailable": return "Unavailable ref";
    default: return kind || "Item";
  }
}

function depSearchWords(q) {
  return String(q || "").trim().toLowerCase().split(/\s+/).filter(Boolean);
}

function depNodeMatchesWords(node, words) {
  if (!words.length) return true;
  const hay = [
    node.title,
    node.id,
    node.short_id,
    node.repo,
    node.repo_path,
    node.status,
    node.kind,
    node.reason,
    node.next,
    node.hold_source,
    ...(node.recovery_decisions || []).map((d) => `${d.summary} ${d.status}`),
  ].filter(Boolean).join(" ").toLowerCase();
  return words.every((word) => hay.includes(word));
}

function depRootMatchesWords(root, words, nodesByKey) {
  if (!words.length) return true;
  const rootHay = [
    root.title,
    root.key,
    root.short_id,
    root.repo,
    root.repo_path,
    root.status,
    root.kind,
    root.reason,
    root.next,
    root.hold_source,
  ].filter(Boolean).join(" ").toLowerCase();
  if (words.every((w) => rootHay.includes(w))) return true;
  for (const key of [...(root.node_keys || []), ...(root.all_affected || []), ...(root.external_blockers || [])]) {
    const node = nodesByKey.get(key);
    if (node && depNodeMatchesWords(node, words)) return true;
  }
  return false;
}

function depRootMatchesGroup(root, group) {
  if (group === "all") return true;
  if (group === "issues") return root.kind === "cycle" || root.kind === "missing" || root.kind === "unavailable";
  return root.bucket === group;
}

function depRootMatchesRepo(root, repo, nodesByKey) {
  if (!repo) return true;
  if (root.repo === repo) return true;
  for (const key of [...(root.node_keys || []), ...(root.all_affected || [])]) {
    const node = nodesByKey.get(key);
    if (node && node.repo === repo) return true;
  }
  return false;
}

/* Walk a directed chain (upstream or downstream) safely without infinite
   recursion or exponential DAG blowup. Every item carries its exact hop
   distance, immediate parent, whether it is already listed via another path
   (shared diamond node), and whether the step closes a cycle. */
function buildChainRows(startKeys, direction, nodesByKey) {
  const rows = [];
  const visited = new Set(startKeys);
  const ancestors = new Set(startKeys);
  const neighbors = (key) => {
    const node = nodesByKey.get(key);
    return (direction === "up" ? node?.upstream_ids : node?.downstream_ids) || [];
  };
  for (const start of startKeys) {
    const stack = [{ key: start, ids: neighbors(start), index: 0 }];
    while (stack.length) {
      const frame = stack[stack.length - 1];
      if (frame.index === frame.ids.length) {
        stack.pop();
        if (frame.key !== start) ancestors.delete(frame.key);
        continue;
      }
      const childKey = frame.ids[frame.index++];
      const child = nodesByKey.get(childKey);
      if (!child) continue;
      const depth = stack.length;
      const isCycleBack = ancestors.has(childKey);
      const alreadyListed = !isCycleBack && visited.has(childKey);
      rows.push({
        key: childKey,
        node: child,
        parentKey: frame.key,
        parentShort: nodesByKey.get(frame.key).short_id,
        depth,
        indent: Math.min(depth - 1, DEP_MAX_INDENT),
        isCycleBack,
        alreadyListed,
      });
      if (isCycleBack || alreadyListed) continue;
      visited.add(childKey);
      ancestors.add(childKey);
      stack.push({ key: childKey, ids: neighbors(childKey), index: 0 });
    }
  }
  return rows;
}

// URL filters identify a node, not the component's position in the current sort.
function selectedDependencyComponent(data, anchor) {
  return data.nodes.find((node) => node.key === anchor)?.component_id;
}

function depDetailLink(dest, controlKey, { quiet = true } = {}) {
  if (!dest || !dest.href) return null;
  return el("a", {
    class: quiet ? "btn btn-quiet" : "btn btn-gold",
    href: dest.href,
    text: dest.label || "Open details",
    "data-dep-control-key": controlKey,
  });
}

function depMetaRow(item, { componentCount = 1, showCycle = true, showStuck = true } = {}) {
  const row = el("div", { class: "dep-meta" },
    el("span", { class: "dep-kind", text: depKindLabel(item.kind) }),
    chip(item.status, depStatusTable(item.kind)),
    el("code", { class: "dep-id", title: item.id || item.key, text: item.short_id || shortId(item.key) }));
  if (item.repo) {
    row.append(el("span", { class: "dep-badge", title: item.repo_path || item.repo, text: item.repo }));
  }
  if (item.hold_source) {
    const label = item.hold_source === "disk_wait" ? "Disk wait"
      : item.hold_source === "manual" ? "Manual hold"
      : item.hold_source === "machine" ? "Machine hold" : item.hold_source;
    row.append(el("span", { class: "dep-badge", "data-tone": "rust", text: label }));
  }
  if (item.question_routing === "routed_chat") {
    row.append(el("span", { class: "dep-badge", "data-tone": "gold", text: "In task chat" }));
  } else if (item.question_routing === "pending_delivery") {
    row.append(el("span", { class: "dep-badge", "data-tone": "rust", text: "Pending chat delivery" }));
  }
  if (showCycle && item.cycle_id) {
    row.append(el("span", { class: "dep-badge", "data-tone": "rust", text: "In cycle" }));
  }
  if (showStuck && (item.is_stuck || item.stuck_affected > 0)) {
    row.append(el("span", { class: "dep-badge", "data-tone": "rust", text: "Stuck" }));
  }
  if (componentCount > 1 && item.component_id) {
    row.append(el("span", { class: "dep-badge", text: `Component #${item.component_id}` }));
  }
  return row;
}

function depRecoveryBlock(decisions, keyPrefix) {
  if (!decisions || !decisions.length) return null;
  const box = el("div", { class: "dep-recovery-list" },
    el("strong", { text: "Pending recovery decision (informational, not a dependency edge):" }));
  for (const decision of decisions) {
    const item = el("div", { class: "dep-recovery-item" },
      el("span", { text: `${decision.short_id} (${decision.status}): ${decision.summary}` }),
      el("span", { text: decision.next }));
    if (decision.destination && decision.destination.href) {
      item.append(el("a", {
        href: decision.destination.href,
        text: decision.destination.label || "Open decision",
        "data-dep-control-key": `${keyPrefix}:recovery:${decision.id}`,
      }));
    }
    box.append(item);
  }
  return box;
}

function renderChainItem(row, direction, keyPrefix, { showReason = true } = {}) {
  const { node, depth, indent, parentShort, isCycleBack, alreadyListed } = row;
  const hopParts = [];
  if (direction === "up") {
    hopParts.push(depth === 1 ? "Direct prerequisite" : `Prerequisite · ${depth} hops (via ${parentShort})`);
  } else {
    hopParts.push(depth === 1 ? `Directly waits on ${parentShort}` : `Dependent · ${depth} hops (via ${parentShort})`);
  }
  if (isCycleBack) hopParts.push("Cycle back — loop stops here");
  else if (alreadyListed) hopParts.push("Shared — already listed above");
  else if (direction === "down" && (node.upstream_ids || []).length > 1) {
    hopParts.push(`Shared · waits on ${node.upstream_ids.length} prerequisites`);
  } else if (direction === "up" && (node.downstream_ids || []).length > 1) {
    hopParts.push(`Shared · blocks ${node.downstream_ids.length} tasks`);
  }

  const li = el("li", {
    class: "dep-chain-item",
    style: `--dep-indent: ${indent}`,
    "data-dir": direction,
    "data-node-key": node.key,
    "data-cycle": isCycleBack || node.cycle_id ? "1" : null,
    "data-repeat": alreadyListed ? "1" : null,
  },
    el("div", { class: "dep-chain-hop", text: hopParts.join(" · ") }),
    depMetaRow(node, { componentCount: 1, showCycle: !isCycleBack, showStuck: false }),
    el("p", { class: "dep-chain-title", text: node.title }));

  if (showReason && node.reason) {
    li.append(el("p", { class: "dep-chain-reason", text: `Why: ${node.reason}` }));
  }

  const actions = el("div", { class: "dep-chain-actions" },
    el("button", {
      class: "btn btn-quiet",
      type: "button",
      text: "Inspect",
      "data-dep-focus": node.key,
      "data-dep-control-key": `${keyPrefix}:focus:${node.key}:${depth}:${parentShort}`,
      onclick: () => focusDependencyItem(node.key),
    }));
  const detail = depDetailLink(node.destination, `${keyPrefix}:detail:${node.key}:${depth}:${parentShort}`);
  if (detail) actions.append(detail);
  li.append(actions);
  return li;
}

function renderRootCard(root, data, nodesByKey, focusedKey) {
  const isCurrent = focusedKey === root.key;
  const primaryNode = nodesByKey.get(root.key) || null;
  const card = el("li", {
    class: "dep-card",
    "data-root-key": root.key,
    "data-bucket": root.bucket,
    "data-kind": root.kind,
    "aria-current": isCurrent ? "true" : null,
  },
    depMetaRow(root, { componentCount: data.summary.component_count }),
    el("h3", { class: "dep-title", text: root.title }));

  if (root.reason) {
    const label = root.kind === "task" && root.status === "held" ? "Hold reason: "
      : root.kind === "task" && root.status === "blocked" ? "Block reason: "
      : "Reason: ";
    card.append(el("p", { class: "dep-reason" },
      el("span", { class: "dep-reason-label", text: label }),
      root.reason));
  }
  if (root.next) {
    card.append(el("p", { class: "dep-next", text: root.next }));
  }
  if (primaryNode && primaryNode.recovery_decisions && primaryNode.recovery_decisions.length) {
    card.append(depRecoveryBlock(primaryNode.recovery_decisions, `root:${root.key}`));
  }

  // For cycle roots, show cycle members and any external prerequisites alongside.
  if (root.kind === "cycle") {
    const peersBox = el("div", { class: "dep-cycle-peers" },
      el("p", { class: "dep-cycle-peers-title", text: `Tasks in this cycle (${root.node_keys.length}):` }));
    const peerList = el("ul", { class: "dep-peer-list" });
    for (const memberKey of root.node_keys) {
      const m = nodesByKey.get(memberKey);
      if (!m) continue;
      const peerActions = el("div", { class: "dep-chain-actions" },
        el("button", {
          class: "btn btn-quiet",
          type: "button",
          text: "Inspect",
          "data-dep-focus": m.key,
          "data-dep-control-key": `cycle:${root.key}:focus:${m.key}`,
          onclick: () => focusDependencyItem(m.key),
        }));
      const detail = depDetailLink(m.destination, `cycle:${root.key}:detail:${m.key}`);
      if (detail) peerActions.append(detail);
      peerList.append(el("li", { class: "dep-chain-item", "data-cycle": "1" },
        depMetaRow(m, { componentCount: 1, showCycle: false, showStuck: false }),
        el("p", { class: "dep-chain-title", text: m.title }),
        m.reason ? el("p", { class: "dep-chain-reason", text: `Why: ${m.reason}` }) : null,
        peerActions));
    }
    peersBox.append(peerList);
    if (root.external_blockers && root.external_blockers.length) {
      peersBox.append(el("p", {
        class: "dep-cycle-peers-title",
        text: `Also blocked outside the cycle by (${root.external_blockers.length}):`,
      }));
      const extList = el("ul", { class: "dep-peer-list" });
      for (const extKey of root.external_blockers) {
        const ext = nodesByKey.get(extKey);
        if (!ext) continue;
        const extActions = el("div", { class: "dep-chain-actions" },
          el("button", {
            class: "btn btn-quiet",
            type: "button",
            text: "Inspect",
            "data-dep-focus": ext.key,
            "data-dep-control-key": `cycle:${root.key}:ext-focus:${ext.key}`,
            onclick: () => focusDependencyItem(ext.key),
          }));
        const detail = depDetailLink(ext.destination, `cycle:${root.key}:ext-detail:${ext.key}`);
        if (detail) extActions.append(detail);
        extList.append(el("li", { class: "dep-chain-item", "data-dir": "up" },
          depMetaRow(ext, { componentCount: 1, showCycle: false, showStuck: false }),
          el("p", { class: "dep-chain-title", text: ext.title }),
          extActions));
      }
      peersBox.append(extList);
    }
    card.append(peersBox);
  }

  const impactText = root.kind === "cycle"
    ? `Affects ${plural(root.total_affected, "blocked task", "blocked tasks")} (${plural(root.node_keys.length, "task", "tasks")} in cycle${root.direct_dependents.length ? `, ${plural(root.direct_dependents.length, "direct outside dependent", "direct outside dependents")}` : ""})`
    : `Blocks ${plural(root.direct_affected, "direct task", "direct tasks")} · ${plural(root.total_affected, "total downstream task", "total downstream tasks")}`;
  card.append(el("p", { class: "dep-impact", text: impactText }));

  const expanded = dependenciesState.expandedRoots.has(root.key);
  const chainRegionId = `dep-chain-${encodeURIComponent(root.key).replace(/[^a-zA-Z0-9_-]/g, "_")}`;
  const hasExpandable = root.kind === "cycle"
    ? root.direct_dependents.length > 0
    : root.total_affected > 0;

  const actions = el("div", { class: "dep-actions" },
    el("button", {
      class: isCurrent ? "btn btn-gold" : "btn btn-quiet",
      type: "button",
      text: isCurrent ? "Inspecting chain" : "Inspect chain",
      "aria-pressed": isCurrent ? "true" : "false",
      "data-dep-focus": root.key,
      "data-dep-control-key": `root:focus:${root.key}`,
      onclick: () => focusDependencyItem(root.key, { clearTrail: true }),
    }));

  if (hasExpandable) {
    const downCount = root.kind === "cycle"
      ? root.all_affected.filter((k) => !root.node_keys.includes(k)).length
      : root.total_affected;
    actions.append(el("button", {
      class: "btn btn-quiet",
      type: "button",
      text: expanded ? `Hide downstream (${downCount})` : `Show downstream (${downCount})`,
      "aria-expanded": expanded ? "true" : "false",
      "aria-controls": chainRegionId,
      "data-dep-control-key": `root:expand:${root.key}`,
      onclick: () => {
        if (dependenciesState.expandedRoots.has(root.key)) {
          dependenciesState.expandedRoots.delete(root.key);
        } else {
          dependenciesState.expandedRoots.add(root.key);
        }
        renderDependencies({ force: true });
      },
    }));
  }

  // Exact server-authoritative detail link (omitted for missing/unavailable/undelivered).
  if (root.kind !== "cycle") {
    const detail = depDetailLink(root.destination, `root:detail:${root.key}`);
    if (detail) actions.append(detail);
  }
  card.append(actions);

  if (expanded && hasExpandable) {
    const startKeys = root.kind === "cycle" ? root.node_keys : [root.key];
    const allRows = buildChainRows(startKeys, "down", nodesByKey).filter(
      (row) => root.kind !== "cycle" || !root.node_keys.includes(row.key),
    );
    const showAll = dependenciesState.showAllRoots.has(root.key);
    const visibleRows = showAll ? allRows : allRows.slice(0, DEP_INLINE_LIMIT);
    const wrap = el("div", { class: "dep-chain-wrap", id: chainRegionId });
    const list = el("ol", { class: "dep-chain-list" });
    for (const row of visibleRows) {
      list.append(renderChainItem(row, "down", `root-chain:${root.key}`));
    }
    wrap.append(list);
    if (!showAll && allRows.length > DEP_INLINE_LIMIT) {
      wrap.append(el("button", {
        class: "btn btn-quiet",
        type: "button",
        text: `Show all ${allRows.length} downstream links`,
        "data-dep-control-key": `root:show-all:${root.key}`,
        onclick: () => {
          dependenciesState.showAllRoots.add(root.key);
          renderDependencies({ force: true });
        },
      }));
    }
    card.append(wrap);
  }
  return card;
}

function renderInspector(data, nodesByKey, cyclesByKey, params) {
  const host = $("dependencies-inspector");
  const focusKey = params.focus;
  const wide = Boolean(splitMedia && splitMedia.matches);

  if (!focusKey) {
    if (!wide) {
      show(host, false);
      clear(host);
      return;
    }
    show(host, true);
    const box = el("div", { class: "dep-inspector-placeholder" },
      el("h2", { class: "dep-bucket-title", text: "Relationship inspector" }),
      el("p", {
        text: "Select \"Inspect chain\" on any root blocker or downstream task to trace its upstream prerequisites and downstream impact side by side.",
      }));
    if (data.components.length > 1) {
      box.append(el("h3", { class: "dep-section-head", text: `Connected components (${data.components.length})` }));
      const list = el("ul", { class: "dep-comp-list" });
      for (const comp of data.components) {
        const active = selectedDependencyComponent(data, params.comp) === comp.id;
        list.append(el("li", {}, el("button", {
          class: active ? "btn btn-gold dep-comp-btn" : "btn btn-quiet dep-comp-btn",
          type: "button",
          "aria-pressed": active ? "true" : "false",
          "data-dep-control-key": `inspector:comp:${comp.anchor}`,
          onclick: () => setDependenciesParams({ comp: active ? "" : comp.anchor }),
        },
          el("span", { text: `Component #${comp.id}${comp.has_cycle ? " · cycle" : ""}` }),
          el("span", {
            text: `${plural(comp.blocked_count, "blocked", "blocked")} · ${plural(comp.root_keys.length, "root", "roots")}`,
          }))));
      }
      box.append(list);
    }
    host.replaceChildren(box);
    return;
  }

  show(host, true);
  const node = nodesByKey.get(focusKey) || null;
  const cycle = cyclesByKey.get(focusKey) || null;

  const card = el("div", { class: "dep-inspector-card" });
  const bar = el("div", { class: "dep-inspector-bar" },
    el("button", {
      class: "btn btn-quiet",
      type: "button",
      text: "\u2190 All blockers",
      "data-dep-control-key": "inspector:back",
      onclick: () => focusDependencyItem(null),
    }));
  const compId = node ? node.component_id : (cycle ? cycle.component_id : null);
  if (compId && data.summary.component_count > 1) {
    bar.append(el("span", { class: "dep-badge", text: `Component #${compId} of ${data.summary.component_count}` }));
  }
  card.append(bar);

  if (dependenciesState.trail.length > 1) {
    const trail = el("nav", { class: "dep-trail", "aria-label": "Inspection trail" });
    dependenciesState.trail.forEach((step, idx) => {
      if (idx > 0) trail.append(el("span", { "aria-hidden": "true", text: "\u2192" }));
      const isLast = step.key === focusKey;
      trail.append(el("button", {
        class: "dep-trail-btn",
        type: "button",
        title: step.label,
        "aria-current": isLast ? "step" : null,
        "data-dep-control-key": `inspector:trail:${step.key}`,
        text: step.short,
        onclick: () => focusDependencyItem(step.key),
      }));
    });
    card.append(trail);
  }

  if (!node && !cycle) {
    card.append(
      el("h2", { class: "dep-title", id: "dependencies-inspector-h", tabindex: "-1", text: `Focused item ${shortId(focusKey)} is no longer active` }),
      el("p", {
        class: "dep-next",
        text: "This task or question is no longer part of an active dependency chain (it may have completed, been answered, or been released).",
      }));
    host.replaceChildren(card);
    return;
  }

  const filterActive = Boolean(params.q || params.group !== "all" || params.repo || params.comp);
  if (filterActive) {
    card.append(el("p", {
      class: "dep-section-empty",
      text: "Showing the complete upstream and downstream relationships for this item regardless of active overview filters.",
    }));
  }

  // 1. UPSTREAM SECTION (what this item waits on)
  const upKeys = cycle ? cycle.members : [node.key];
  const upRows = buildChainRows(upKeys, "up", nodesByKey).filter(
    (row) => !cycle || !cycle.members.includes(row.key),
  );
  const upSection = el("section", { class: "dep-section", "aria-label": "Upstream prerequisites" },
    el("h2", {
      class: "dep-section-head",
      text: `\u2191 Upstream \u2014 Waits on (${upRows.length ? new Set(upRows.map((r) => r.key)).size : 0})`,
    }));
  if (upRows.length) {
    const list = el("ol", { class: "dep-chain-list" });
    for (const row of upRows) {
      list.append(renderChainItem(row, "up", `insp-up:${focusKey}`));
    }
    upSection.append(list);
  } else {
    upSection.append(el("p", {
      class: "dep-section-empty",
      text: cycle
        ? "No prerequisites outside this cycle; every member waits only on tasks inside the cycle."
        : "Root blocker — nothing upstream in the dependency graph.",
    }));
  }
  card.append(upSection);

  // 2. FOCUSED ITEM CENTER CARD
  const centerSection = el("section", { class: "dep-section", "aria-label": "Focused item" },
    el("h2", { class: "dep-section-head", text: "Focused item" }));
  const center = el("div", { class: "dep-focus-center" });
  if (node) {
    center.append(
      depMetaRow(node, { componentCount: data.summary.component_count }),
      el("h3", { class: "dep-title", id: "dependencies-inspector-h", tabindex: "-1", text: node.title }));
    if (node.reason) {
      const label = node.status === "held" ? "Hold reason: " : node.status === "blocked" ? "Block reason: " : "Reason: ";
      center.append(el("p", { class: "dep-reason" },
        el("span", { class: "dep-reason-label", text: label }),
        node.reason));
    }
    if (node.next) center.append(el("p", { class: "dep-next", text: node.next }));
    if (node.recovery_decisions && node.recovery_decisions.length) {
      center.append(depRecoveryBlock(node.recovery_decisions, `insp:${node.key}`));
    }
    if (node.cycle_id && cyclesByKey.has(node.cycle_id)) {
      const c = cyclesByKey.get(node.cycle_id);
      const others = c.members.filter((m) => m !== node.key);
      center.append(el("p", {
        class: "dep-next",
        text: others.length
          ? `Part of a ${c.members.length}-task dependency cycle with ${others.map((k) => shortId(k)).join(", ")}.`
          : "Self-dependency cycle: this task directly waits on itself.",
      }));
    }
    const detail = depDetailLink(node.destination, `insp:detail:${node.key}`, { quiet: false });
    if (detail) center.append(el("div", { class: "dep-actions" }, detail));
  } else if (cycle) {
    const rootObj = data.roots.find((r) => r.key === cycle.key);
    center.append(
      depMetaRow(rootObj || { kind: "cycle", status: "cycle", key: cycle.key, short_id: shortId(cycle.members[0]) },
        { componentCount: data.summary.component_count }),
      el("h3", {
        class: "dep-title",
        id: "dependencies-inspector-h",
        tabindex: "-1",
        text: rootObj ? rootObj.title : `Dependency cycle (${cycle.members.length} tasks)`,
      }),
      el("p", {
        class: "dep-next",
        text: "Dependency cycle: inspect the linked tasks and use task triage or an owning chat to break the wait.",
      }));
    const membersList = el("ul", { class: "dep-chain-list" });
    for (const memberKey of cycle.members) {
      const m = nodesByKey.get(memberKey);
      if (!m) continue;
      const acts = el("div", { class: "dep-chain-actions" },
        el("button", {
          class: "btn btn-quiet",
          type: "button",
          text: "Inspect task",
          "data-dep-focus": m.key,
          "data-dep-control-key": `insp-cycle:focus:${m.key}`,
          onclick: () => focusDependencyItem(m.key),
        }));
      const d = depDetailLink(m.destination, `insp-cycle:detail:${m.key}`);
      if (d) acts.append(d);
      membersList.append(el("li", { class: "dep-chain-item", "data-cycle": "1" },
        depMetaRow(m, { componentCount: 1, showCycle: false, showStuck: false }),
        el("p", { class: "dep-chain-title", text: m.title }),
        acts));
    }
    center.append(membersList);
  }
  centerSection.append(center);
  card.append(centerSection);

  // 3. DOWNSTREAM SECTION (what waits on this item)
  const downKeys = cycle ? cycle.members : [node.key];
  const downRows = buildChainRows(downKeys, "down", nodesByKey).filter(
    (row) => !cycle || !cycle.members.includes(row.key),
  );
  const uniqueDown = new Set(downRows.map((r) => r.key)).size;
  const downSection = el("section", { class: "dep-section", "aria-label": "Downstream dependents" },
    el("h2", {
      class: "dep-section-head",
      text: `\u2193 Downstream \u2014 Blocked by this (${uniqueDown})`,
    }));
  if (downRows.length) {
    const list = el("ol", { class: "dep-chain-list" });
    for (const row of downRows) {
      list.append(renderChainItem(row, "down", `insp-down:${focusKey}`));
    }
    downSection.append(list);
  } else {
    downSection.append(el("p", {
      class: "dep-section-empty",
      text: "Leaf task — no other tasks are currently waiting on this item.",
    }));
  }
  card.append(downSection);

  host.replaceChildren(card);
}

function renderDependenciesToolbarControls(data, params) {
  const groupsHost = $("dependencies-groups");
  const issueCount = data.roots.filter(
    (r) => r.kind === "cycle" || r.kind === "missing" || r.kind === "unavailable",
  ).length;
  const groupCounts = {
    all: data.roots.length,
    action: data.summary.action_root_count,
    progressing: data.summary.progressing_root_count,
    settling: data.summary.settling_root_count,
    issues: issueCount,
  };
  const visibleGroups = DEP_GROUPS.filter((g) => g.id === "all" || g.id === "action" || groupCounts[g.id] > 0);
  groupsHost.replaceChildren(...visibleGroups.map((g) => el("button", {
    class: "state-chip",
    type: "button",
    role: "radio",
    "aria-checked": params.group === g.id ? "true" : "false",
    "data-group": g.id,
    "data-dep-control-key": `toolbar:group:${g.id}`,
    text: `${g.label} (${groupCounts[g.id]})`,
    onclick: () => setDependenciesParams({ group: g.id }),
  })));

  const repoSel = $("dependencies-repo");
  const repos = data.summary.repos || [];
  const showRepo = repos.length > 1 || Boolean(params.repo);
  show(repoSel, showRepo);
  if (showRepo) {
    const options = [el("option", { value: "", text: `All repos (${repos.length})` })];
    for (const r of repos) options.push(el("option", { value: r, text: r }));
    if (params.repo && !repos.includes(params.repo)) {
      options.push(el("option", { value: params.repo, text: `${params.repo} (no matches)` }));
    }
    repoSel.replaceChildren(...options);
    repoSel.value = params.repo;
  }

  const compSel = $("dependencies-component");
  const comps = data.components || [];
  const selectedComp = selectedDependencyComponent(data, params.comp);
  const showComp = comps.length > 1 || Boolean(params.comp);
  show(compSel, showComp);
  if (showComp) {
    const options = [el("option", { value: "", text: `All groups (${comps.length})` })];
    for (const c of comps) {
      options.push(el("option", {
        value: c.id === selectedComp ? params.comp : c.anchor,
        text: `Component #${c.id} (${plural(c.blocked_count, "blocked", "blocked")}${c.has_cycle ? ", cycle" : ""})`,
      }));
    }
    if (params.comp && selectedComp === undefined) {
      options.push(el("option", { value: params.comp, text: "Selected component (no matches)" }));
    }
    compSel.replaceChildren(...options);
    compSel.value = params.comp;
  }
  show($("dependencies-selects"), showRepo || showComp);
  syncDependenciesToolbar(params);
}

function renderDependencies({ force = false } = {}) {
  const { data, loaded, loading, error, lastOkAt } = dependenciesState;
  const statusBox = $("dependencies-status");
  const msgEl = $("dependencies-message");
  const retryBtn = $("dependencies-retry");
  const partialEl = $("dependencies-partial");
  const emptyEl = $("dependencies-empty");
  const explorerEl = $("dependencies-explorer");
  const countEl = $("dependencies-count");
  const layoutEl = $("dependencies-layout");
  const overviewEl = $("dependencies-overview");
  const inspectorEl = $("dependencies-inspector");
  const params = depRouteParams();

  // Honest status / error / loading states (never misleadingly claim a snapshot
  // when none was ever loaded or when the last successful check was empty).
  const hasSnapshotData = Boolean(loaded && data && data.nodes.length > 0);
  const timeText = lastOkAt ? clock(lastOkAt) : "";
  let statusMessage = "";
  let isErrorBanner = false;
  if (!loaded && error) {
    statusMessage = `Could not load dependencies: ${error}.`;
    isErrorBanner = true;
  } else if (!loaded) {
    statusMessage = "Loading dependencies…";
  } else if (error && !data.complete) {
    statusMessage = `Refresh failed (${error}). Showing the last incomplete scan${timeText ? ` from ${timeText}` : ""}; data may be stale.`;
    isErrorBanner = true;
  } else if (error && !hasSnapshotData) {
    statusMessage = `Refresh failed (${error}). No active dependencies were present at the last successful check${timeText ? ` (${timeText})` : ""}; current status may be out of date.`;
    isErrorBanner = true;
  } else if (error && hasSnapshotData) {
    statusMessage = `Refresh failed (${error}). Showing the last successful snapshot${timeText ? ` from ${timeText}` : ""}; data may be stale.`;
    isErrorBanner = true;
  }
  setText(msgEl, statusMessage);
  setAttr(statusBox, "data-error", isErrorBanner ? "1" : null);
  show(statusBox, Boolean(statusMessage));
  show(retryBtn, Boolean(error));

  if (!loaded || !data) {
    show(partialEl, false);
    show(emptyEl, false);
    show(explorerEl, false);
    show(countEl, false);
    return;
  }

  const partialWarning = !data.complete
    ? "Some task or question records could not be read. Showing readable dependencies only; affected work and totals may be incomplete."
    : "";
  setText(partialEl, partialWarning);
  show(partialEl, Boolean(partialWarning));

  if (!data.nodes.length) {
    const viewEl = $("view-dependencies");
    if (explorerEl.contains(document.activeElement)) $("dependencies-h").focus({ preventScroll: true });
    show(countEl, false);
    show(explorerEl, false);
    show(emptyEl, !error && data.complete);
    dependenciesState.renderKey = `empty:${data.complete}:${error || ""}`;
    return;
  }

  show(emptyEl, false);
  show(explorerEl, true);

  const wide = Boolean(splitMedia && splitMedia.matches);
  const renderKey = JSON.stringify([
    dependenciesState.dataKey,
    params,
    wide,
    [...dependenciesState.expandedRoots].sort(),
    [...dependenciesState.showAllRoots].sort(),
    dependenciesState.trail.map((t) => t.key),
  ]);
  if (!force && renderKey === dependenciesState.renderKey) return;
  dependenciesState.renderKey = renderKey;

  const s = data.summary;
  const countParts = [
    plural(s.blocked_tasks, "blocked task", "blocked tasks"),
    plural(s.root_count, "root blocker", "root blockers"),
  ];
  if (s.action_root_count > 0) countParts.push(`${s.action_root_count} needing attention`);
  if (s.cycle_count > 0) countParts.push(plural(s.cycle_count, "cycle", "cycles"));
  if (s.component_count > 1) countParts.push(plural(s.component_count, "component", "components"));
  setText(countEl, countParts.join(" · "));
  show(countEl, true);

  // Preserve keyboard focus & scroll across live refreshes.
  const active = document.activeElement;
  const activeInRebuilt = active && (overviewEl.contains(active) || inspectorEl.contains(active) || $("dependencies-groups").contains(active));
  const savedControlKey = activeInRebuilt ? active.getAttribute("data-dep-control-key") : null;
  const savedScrollY = window.scrollY;
  const savedInspectorScroll = inspectorEl.scrollTop;

  renderDependenciesToolbarControls(data, params);
  setAttr(explorerEl, "data-focused", params.focus ? "1" : null);
  setAttr(layoutEl, "data-focused", params.focus ? "1" : null);

  const nodesByKey = new Map(data.nodes.map((n) => [n.key, n]));
  const cyclesByKey = new Map(data.cycles.map((c) => [c.key, c]));
  const words = depSearchWords(params.q);
  const selectedComp = selectedDependencyComponent(data, params.comp);

  const filteredRoots = data.roots.filter((root) => (
    depRootMatchesGroup(root, params.group)
    && depRootMatchesRepo(root, params.repo, nodesByKey)
    && (!params.comp || root.component_id === selectedComp)
    && depRootMatchesWords(root, words, nodesByKey)
  ));

  const matchingBlockedTasks = words.length
    ? data.nodes.filter((n) => (
      n.kind === "task" && n.status === "blocked"
      && (!params.repo || n.repo === params.repo)
      && (!params.comp || n.component_id === selectedComp)
      && depNodeMatchesWords(n, words)
    ))
    : [];

  const filterActive = Boolean(words.length || params.group !== "all" || params.repo || params.comp);
  const filterNote = $("dependencies-filter-note");
  if (filterActive) {
    setText(filterNote, `Showing ${plural(filteredRoots.length, "root blocker", "root blockers")} of ${data.roots.length}${matchingBlockedTasks.length ? ` · ${plural(matchingBlockedTasks.length, "matching blocked task", "matching blocked tasks")}` : ""}.`);
    show(filterNote, true);
  } else {
    show(filterNote, false);
  }

  const overviewFrag = document.createDocumentFragment();
  if (!filteredRoots.length && !matchingBlockedTasks.length) {
    overviewFrag.append(el("div", { class: "empty" },
      el("p", { text: "No root blockers or tasks match the current filters." }),
      el("button", {
        class: "btn btn-quiet",
        type: "button",
        text: "Reset filters",
        "data-dep-control-key": "overview:reset-filters",
        onclick: () => setDependenciesParams({ q: "", group: "all", repo: "", comp: "" }),
      })));
  } else {
    for (const bucket of ["action", "progressing", "settling"]) {
      const groupRoots = filteredRoots.filter((r) => r.bucket === bucket);
      if (!groupRoots.length) continue;
      const meta = DEP_BUCKET_META[bucket];
      const section = el("section", { class: "dep-bucket", "data-bucket": bucket },
        el("div", { class: "dep-bucket-head" },
          el("h2", { class: "dep-bucket-title", text: `${meta.title} (${groupRoots.length})` }),
          el("p", { class: "dep-bucket-sub", text: meta.sub })));
      const list = el("ul", { class: "dep-card-list" });
      for (const root of groupRoots) {
        list.append(renderRootCard(root, data, nodesByKey, params.focus));
      }
      section.append(list);
      overviewFrag.append(section);
    }

    if (matchingBlockedTasks.length) {
      const section = el("section", { class: "dep-bucket", "data-bucket": "matches" },
        el("div", { class: "dep-bucket-head" },
          el("h2", { class: "dep-bucket-title", text: `Matching blocked tasks (${matchingBlockedTasks.length})` }),
          el("p", { class: "dep-bucket-sub", text: "Direct search hits among blocked tasks; inspect any task to see all of its upstream prerequisites." })));
      const list = el("ul", { class: "dep-card-list" });
      for (const task of matchingBlockedTasks) {
        const isCurrent = params.focus === task.key;
        const card = el("li", {
          class: "dep-card",
          "data-bucket": task.is_stuck ? "action" : "progressing",
          "data-kind": task.kind,
          "aria-current": isCurrent ? "true" : null,
        },
          depMetaRow(task, { componentCount: data.summary.component_count }),
          el("h3", { class: "dep-title", text: task.title }),
          task.reason ? el("p", { class: "dep-reason" },
            el("span", { class: "dep-reason-label", text: "Block reason: " }), task.reason) : null,
          el("p", {
            class: "dep-impact",
            text: `Waits on ${plural(task.upstream_ids.length, "direct prerequisite", "direct prerequisites")} · blocks ${plural(task.downstream_count, "downstream task", "downstream tasks")}`,
          }));
        const acts = el("div", { class: "dep-actions" },
          el("button", {
            class: isCurrent ? "btn btn-gold" : "btn btn-quiet",
            type: "button",
            text: isCurrent ? "Inspecting chain" : "Inspect chain",
            "data-dep-focus": task.key,
            "data-dep-control-key": `match:focus:${task.key}`,
            onclick: () => focusDependencyItem(task.key, { clearTrail: true }),
          }));
        const d = depDetailLink(task.destination, `match:detail:${task.key}`);
        if (d) acts.append(d);
        card.append(acts);
        list.append(card);
      }
      section.append(list);
      overviewFrag.append(section);
    }
  }
  overviewEl.replaceChildren(overviewFrag);
  renderInspector(data, nodesByKey, cyclesByKey, params);

  if (dependenciesState.pendingFocusMove) {
    dependenciesState.pendingFocusMove = false;
    const target = params.focus
      ? $("dependencies-inspector-h") || inspectorEl.querySelector("button, a")
      : $("dependencies-h");
    if (target) target.focus({ preventScroll: true });
  } else if (savedControlKey) {
    const restored = $("view-dependencies").querySelector(
      `[data-dep-control-key="${CSS.escape(savedControlKey)}"]`,
    );
    if (restored) restored.focus({ preventScroll: true });
    else $("dependencies-h").focus({ preventScroll: true });
    window.scrollTo({ top: savedScrollY });
    inspectorEl.scrollTop = savedInspectorScroll;
  }
}

function wireDependencies() {
  $("dependencies-retry").addEventListener("click", retryDependencies);
  const searchInput = $("dependencies-search-input");
  const searchClear = $("dependencies-search-clear");
  searchInput.addEventListener("input", () => {
    setDependenciesParams({ q: searchInput.value });
  });
  searchClear.addEventListener("click", () => {
    searchInput.value = "";
    setDependenciesParams({ q: "" });
    searchInput.focus({ preventScroll: true });
  });
  $("dependencies-repo").addEventListener("change", (event) => {
    setDependenciesParams({ repo: event.target.value });
  });
  $("dependencies-component").addEventListener("change", (event) => {
    setDependenciesParams({ comp: event.target.value });
  });
}

/* Opens a Backlog section (if closed) and persists that the same way every
   other collapse toggle does, then scrolls it into view below the sticky
   header - the expand/persist/sticky-offset handling jumpToTask() needs for
   the section holding the card it jumps to, pulled out so a stats tile that
   only names a section (not a task) can reuse exactly that without also
   jumping to a card inside it. */
function revealQueueSection(details) {
  if (!details.open) {
    details.open = true;
    state.queueCollapsed[details.dataset.key] = true;
    saveCollapsed(QUEUE_COLLAPSE_KEY, state.queueCollapsed);
  }
  const header = document.querySelector(".top");
  const gap = header ? Math.ceil(header.getBoundingClientRect().height) + 4 : 0;
  details.style.scrollMarginTop = `${gap}px`;
  const motion = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  details.scrollIntoView({ behavior: motion ? "auto" : "smooth", block: "start" });
}

/* Scroll a task's own card into view and flash it, the closest thing this
   page has to "jump to the detail" - the Queue card already carries the full
   instruction, status, and (via the note above) why it is blocked, so
   there is no second "task detail" screen to navigate to. Opens the card's
   section first: a card sitting in a collapsed section cannot be scrolled
   to at all. */
function jumpToTask(id) {
  const card = document.querySelector(`#queue-sections li.card[data-task-id="${CSS.escape(id)}"]`);
  if (!card) return false;
  const section = card.closest("details.list-section");
  if (section && !section.open) revealQueueSection(section);
  const header = document.querySelector(".top");
  const gap = header ? Math.ceil(header.getBoundingClientRect().height) + 4 : 0;
  card.style.scrollMarginTop = `${gap}px`;
  const motion = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  card.scrollIntoView({ behavior: motion ? "auto" : "smooth", block: "start" });
  card.classList.remove("card-flash");
  // Force a reflow so re-adding the class restarts the animation on a card
  // that was already jumped to once this session.
  void card.offsetWidth;
  card.classList.add("card-flash");
  return true;
}

/* ---- questions --------------------------------------------------------- *
 * An agent inside a run can stop and ask the owner something, and the run
 * parks until it is answered. That makes an open question the only state in
 * this product where nothing anywhere is making progress and no timeout will
 * rescue it: the machine is burning nothing and going nowhere until a human
 * taps. So the question is put in front of the operator from wherever they
 * are — a band above every view, a count on the nav item and in the document
 * title — and the controls to answer it are rendered in place, because a
 * question you have to navigate somewhere else to answer is a question that
 * waits until morning.
 */
const openQuestions = () => (state.questions || []).filter((q) => q.status === "open");
const openFor = (runId) => openQuestions().filter((q) => q.run === runId);

/* Of the open questions, the ones that actually need the owner right now:
   not the ones the owner has already talked back on and is waiting on the
   agent's `magi ask --thread` reply to, unless that follow-up is exhausted.
   `status` cannot tell the two apart -
   see `Question.waiting_on_agent` - which is exactly why this is a separate
   filter from `openQuestions` rather than a tweak to it: `openQuestions` is
   still what the Questions page counts as "blocking a run", and a round trip
   is still blocking, just not on the owner. */
const needsOwnerQuestions = () => openQuestions().filter((q) => q.waiting_on_agent !== true || q.deputy_exhausted === true);

/* Until /api/questions has answered, health's own count is what is known.
   `questions_needs_owner` is health's version of the same filter - see
   `ask::Questions::count_needs_owner` - so the ask bar, the nav badge and the
   title agree with the sharper truth from the moment /api/questions lands. */
function needsOwnerCount() {
  return state.questions === null
    ? Number(state.health && state.health.questions_needs_owner) || 0
    : needsOwnerQuestions().length;
}

function sortQuestions(list) {
  return list.slice().sort((a, b) => {
    const rank = (ASK_ORDER[a.status] ?? 3) - (ASK_ORDER[b.status] ?? 3);
    return rank || (Date.parse(b.asked_at) || 0) - (Date.parse(a.asked_at) || 0);
  });
}

/* RunSummary.waiting is one revision behind an answer the operator has just
   given. Once the questions are loaded they are the sharper truth: a run with
   no open question is not parked, whatever the summary still says. This is
   what makes answering read as immediate instead of as a round trip. */
function isWaiting(run) {
  if (!run.waiting) return false;
  return state.questions === null || openFor(run.id).length > 0;
}

/* ---- markdown ----------------------------------------------------------- *
 * Store-backed internal links are distinct from external Markdown links.
 * Parsing markdown happens once, server-side (`magi::md`), which hands back a
 * tree of typed nodes rather than a string of HTML. What follows is the one
 * and only place this client turns that tree into DOM, with createElement and
 * textContent exactly as everywhere else — there is no second reader of
 * markdown syntax in this file, and no innerHTML anywhere in it. A run's
 * instruction, a standing chat's agent turn and a question's detail all go
 * through `renderMd`; nothing here re-derives structure from the raw string
 * the way the old hand-rolled reader did. */

/* One markdown node to one DOM node. The server already refused to build a
   `link`/`image` node for anything it would be unsafe to render (see
   `magi::md::normalize_link`/`normalize_image`), so this never has to
   inspect a URL itself — it only has to trust the shape it was handed. */
function buildMd(node) {
  switch (node && node.type) {
    case "paragraph":
      return el("p", {}, (node.children || []).map(buildMd));
    case "heading": {
      const level = Math.min(6, Math.max(1, Number(node.level) || 1));
      return el(`h${level}`, {}, (node.children || []).map(buildMd));
    }
    case "bullet_list":
      return el("ul", {}, (node.items || []).map(buildMd));
    case "ordered_list":
      return el("ol", { start: node.start && node.start !== 1 ? node.start : null },
        (node.items || []).map(buildMd));
    case "list_item":
      if (node.checked === null || node.checked === undefined) {
        return el("li", {}, (node.children || []).map(buildMd));
      }
      return el("li", { class: "task" },
        el("input", { type: "checkbox", checked: Boolean(node.checked), disabled: true }),
        (node.children || []).map(buildMd));
    case "block_quote":
      return el("blockquote", {}, (node.children || []).map(buildMd));
    case "thematic_break":
      return el("hr");
    case "code_block":
      return el("pre", { "data-lang": node.lang || null }, el("code", { text: node.code || "" }));
    case "code":
      return el("code", {}, referenceText(node.code || "", true));
    case "emphasis":
      return el("em", {}, (node.children || []).map(buildMd));
    case "strong":
      return el("strong", {}, (node.children || []).map(buildMd));
    case "strikethrough":
      return el("s", {}, (node.children || []).map(buildMd));
    case "internal_link": {
      const child = (node.children || [])[0] || {};
      const code = child.type === "code";
      return referenceText(code ? child.code : child.value, code, node.href, code);
    }
    case "link":
      return el("a", { href: node.href, target: "_blank", rel: "noopener noreferrer" },
        (node.children || []).map(buildMdLiteral));
    case "image":
      return el("img", { src: node.src, alt: node.alt || "", loading: "lazy" });
    case "table":
      return buildMdTable(node);
    case "soft_break":
      return document.createTextNode(" ");
    case "line_break":
      return el("br");
    case "text":
      return referenceText(node.value ?? "");
    default:
      return document.createTextNode("");
  }
}

/* Existing anchors are opaque, including inline code in their label. */
function buildMdLiteral(node) {
  if (node.type === "text") return document.createTextNode(node.value ?? "");
  if (node.type === "code") return el("code", { text: node.code || "" });
  if (node.children) {
    const tags = { emphasis: "em", strong: "strong", strikethrough: "s" };
    return el(tags[node.type] || "span", {}, node.children.map(buildMdLiteral));
  }
  return buildMd(node);
}

function buildMdTable(node) {
  const rows = Array.isArray(node.rows) ? node.rows : [];
  const row = (cells) => el("tr", {}, (Array.isArray(cells) ? cells : []).map((cell) =>
    el(cell.header ? "th" : "td",
      { "data-align": cell.align && cell.align !== "none" ? cell.align : null },
      (cell.children || []).map(buildMd))));
  const head = rows.length ? el("thead", {}, row(rows[0])) : null;
  const body = el("tbody", {}, rows.slice(1).map(row));
  return el("div", { class: "table-scroll" }, el("table", {}, head, body));
}

/* Replace `container`'s children with `nodes` (a server-sent markdown tree)
   turned into DOM. The one call every one of the five markdown surfaces in
   this UI goes through. */
function renderMd(container, nodes) {
  clear(container);
  append(container, (Array.isArray(nodes) ? nodes : []).map(buildMd));
}

/* A prose block rendered from a server-sent markdown tree. `cls` keeps the
   surface's own class; `md` brings the shared markdown styling. */
function mdBlock(cls, nodes) {
  const box = el("div", { class: `${cls} md` });
  renderMd(box, nodes);
  return box;
}

/* Keep the legacy path synchronous until execCommand: HTTP copies need the
   user activation from the click. Callers own their success/failure feedback. */
async function copyText(text) {
  try {
    if (window.isSecureContext && typeof navigator.clipboard?.writeText === "function") {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch { /* A denied modern write may still allow the click's legacy copy. */ }

  const active = document.activeElement;
  const inputSelection = active && typeof active.selectionStart === "number"
    ? [active.selectionStart, active.selectionEnd, active.selectionDirection] : null;
  const selection = window.getSelection();
  const ranges = [];
  if (selection) {
    for (let i = 0; i < selection.rangeCount; i++) ranges.push(selection.getRangeAt(i).cloneRange());
  }
  const scrollX = window.scrollX, scrollY = window.scrollY;
  const scrollParents = [];
  for (let node = active; node; node = node.parentElement) {
    scrollParents.push([node, node.scrollLeft, node.scrollTop]);
  }
  const field = document.createElement("textarea");
  field.value = text;
  field.readOnly = true;
  field.setAttribute("inputmode", "none");
  field.style.cssText = "position:fixed;top:0;left:0;width:1px;height:1px;padding:0;border:0;opacity:0;font-size:16px;pointer-events:none";
  try {
    // A modal makes everything outside it inert, including a body textarea.
    const host = active?.closest("dialog:modal") || document.querySelector("dialog:modal") || document.body;
    host.appendChild(field);
    field.focus({ preventScroll: true });
    field.select();
    field.setSelectionRange(0, field.value.length);
    return document.execCommand("copy") === true;
  } catch {
    return false;
  } finally {
    field.remove();
    if (active && document.activeElement !== active) active.focus({ preventScroll: true });
    if (selection) {
      selection.removeAllRanges();
      for (const range of ranges) selection.addRange(range);
    }
    // Restoring DOM ranges can also change a focused input's selection.
    if (inputSelection) active.setSelectionRange(...inputSelection);
    for (const [node, left, top] of scrollParents) {
      if (node.scrollLeft !== left) node.scrollLeft = left;
      if (node.scrollTop !== top) node.scrollTop = top;
    }
    if (window.scrollX !== scrollX || window.scrollY !== scrollY) window.scrollTo(scrollX, scrollY);
  }
}

/* Question identity belongs to the persisted question, independently of its
   task or run. Keep this disclosure mounted across live updates. */
function createQuestionIdentity() {
  const label = el("summary", { class: "question-id-short" });
  const full = el("code", { class: "question-id-full" });
  const status = el("span", { class: "hint", role: "status" });
  const copy = el("button", {
    class: "btn btn-quiet", type: "button", text: "Copy full ID",
    onclick: async () => {
      const id = root.dataset.questionId;
      setText(status, "");
      const copied = await copyText(id);
      if (root.dataset.questionId !== id) return;
      if (copied) {
        setText(status, "Copied full ID.");
      } else {
        const selection = window.getSelection();
        if (selection) {
          const range = document.createRange();
          range.selectNodeContents(full);
          selection.removeAllRanges();
          selection.addRange(range);
        }
        setText(status, "Could not copy. Select the full ID to copy it manually.");
      }
    },
  });
  const root = el("details", { class: "question-identity" }, label,
    el("div", { class: "question-id-tools" }, full, copy, status));
  root.refs = { label, full, status };
  return root;
}

function updateQuestionIdentity(root, id) {
  if (root.dataset.questionId === id) return;
  root.dataset.questionId = id;
  root.open = false;
  setText(root.refs.label, `#${shortId(id)}`);
  setAttr(root.refs.label, "aria-label", `Question #${shortId(id)}: show full ID`);
  setText(root.refs.full, id);
  setText(root.refs.status, "");
}

/* ---- agent-authored panels --------------------------------------------- *
 * A question may hand over a whole HTML page instead of a paragraph: a table
 * of changed files, a coloured diff, an inline image. This client otherwise
 * refuses to put API data into markup at all, and that rule is not being
 * relaxed here — the panel is never parsed, inspected or inserted by this
 * document. It is fetched by the browser from its own endpoint into an
 * <iframe sandbox> carrying only `allow-popups` and
 * `allow-popups-to-escape-sandbox`. No script inside it runs, it has no origin,
 * and it can reach neither this document, nor its cookies, nor localStorage.
 * The endpoint additionally sends a Content-Security-Policy of
 * `default-src 'none'`, so nothing inside the frame can reach the network
 * either: a panel cannot beacon out through a remote image.
 *
 * Nothing below may add other sandbox tokens. `allow-scripts` would hand a
 * scriptable document to agent-authored HTML and `allow-same-origin` would
 * hand it this session; either one, and rendering the panel stops being
 * defensible. Everything the design wants is done in the frame's own CSS or
 * not at all.
 */

/* A frame without script or same-origin access is opaque in both directions,
   so a 404 inside it looks exactly like a rendered panel and would leave a
   silent blank hole where the evidence should be. The status is therefore
   asked for directly, once per question — the panel of a given question never
   changes — with HEAD, which the route answers identically to GET without
   sending the body. */
async function panelReachable(id) {
  if (state.panelOk.has(id)) return state.panelOk.get(id);
  let reachable = false;
  try {
    const res = await fetch(API.panel(id), { method: "HEAD", cache: "no-store" });
    reachable = res.ok;
  } catch {
    reachable = false;   /* the server went away; that is a failed panel too */
  }
  state.panelOk.set(id, reachable);
  return reachable;
}

/* The one place an iframe is built. The sandbox carries exactly `allow-popups`
   and `allow-popups-to-escape-sandbox`. Without `allow-popups`, links opening in
   new tabs (`target="_blank"`) are silently ignored; without
   `allow-popups-to-escape-sandbox`, the opened tab inherits the sandbox flags
   and destinations like github.com break because they refuse sandboxing. The
   operator accepts opening links in a new tab; whether a link is safe to follow
   is left to the operator's judgement. Never add `allow-scripts` or
   `allow-same-origin`. */
function panelFrame(question, label) {
  return el("iframe", {
    src: API.panel(question.id),
    sandbox: "allow-popups allow-popups-to-escape-sandbox",
    referrerpolicy: "no-referrer",
    title: `${label}: ${question.summary || shortId(question.id)}`,
  });
}

function mountPanel(row, question) {
  const r = row.refs;
  clear(r.panelBox);

  const assets = Array.isArray(question.assets) ? question.assets : [];
  const full = el("button", {
    class: "btn btn-quiet", type: "button", text: "Full screen",
    "aria-label": `Open the panel full screen: ${question.summary || shortId(question.id)}`,
    onclick: () => openPanel(question),
  });
  // This panel is newly opened by the operator and has no snapshot yet.
  const pending = el("p", { class: "frame-note", text: "Loading the panel\u2026" });
  r.panelBox.append(
    el("div", { class: "ask-panel-bar" },
      el("span", { class: "ask-panel-label", text: "Panel from the agent" }),
      full),
    pending,
  );

  panelReachable(question.id).then((reachable) => {
    if (row.dataset.panel !== question.id) return;   /* the row was reused */
    pending.remove();
    if (!reachable) {
      full.disabled = true;
      r.panelBox.append(el("div", { class: "frame-fail" },
        el("span", { text: "The agent attached a panel, but this server cannot serve it." }),
        el("span", { class: "hint", text: "The summary and the context above are all of it that survived \u2014 and the question is still answerable below." }),
      ));
      return;
    }
    r.panelBox.append(
      /* The sill: a fade at the bottom edge saying the panel continues past
         it. It is not the only signal, because a gradient is not a sentence
         and cannot be read out; the note below says the same thing in
         words. */
      el("div", { class: "frame-wrap" }, panelFrame(question, "Panel for"), el("div", { class: "frame-more" })),
      el("p", { class: "frame-note", text: `${assets.length ? `${plural(assets.length, "attachment", "attachments")} \u00b7 ` : ""}The panel scrolls inside this window. Full screen shows all of it.` }),
    );
  });
}

function renderPanel(row, question) {
  const r = row.refs;
  const wanted = question.panel === true;
  show(r.panelBox, wanted);
  if (!wanted) {
    if (row.dataset.panel) {
      row.dataset.panel = "";
      clear(r.panelBox);
    }
    return;
  }
  /* Mounted once. Re-mounting on every SSE tick would restart the frame's
     load and throw away wherever the operator had scrolled inside it. */
  if (row.dataset.panel === question.id) return;
  row.dataset.panel = question.id;
  mountPanel(row, question);
}

/* Full screen, which on a phone is where a unified diff becomes legible at
   all. The frame is built on open and dropped on close, so a dismissed
   dialog holds no live document and no decoded image. */
function openPanel(question) {
  const dialog = $("panel-full");
  setText($("panel-full-h"), question.summary || `Panel ${shortId(question.id)}`);
  const identity = createQuestionIdentity();
  updateQuestionIdentity(identity, question.id);
  $("panel-full-identity").replaceChildren(identity);
  const body = $("panel-full-body");
  clear(body);
  body.append(panelFrame(question, "Panel, full screen, for"));
  if (!dialog.open) dialog.showModal();
  requestAnimationFrame(() => $("panel-full-close").focus());
}

function closePanel() {
  const dialog = $("panel-full");
  if (dialog.open) dialog.close();
  clear($("panel-full-body"));
}

/* ---- merge approval ---------------------------------------------------- *
 * The land loop asks before it merges. Every other question in this product
 * chooses between two futures that can both be revisited; this one ends in a
 * merge, and magi has no way to take that back. So it does not get the same
 * card, and it does not get a single tap.
 */
function isMergeQuestion(question) {
  const choices = (Array.isArray(question.choices) ? question.choices : []).map((c) => String(c).toLowerCase());
  const pair = choices.includes("merge") && choices.includes("hold");
  return pair && (question.node === MERGE_NODE || choices.length === 2);
}

/* The answer is sent back exactly as the question spelt it, whatever case the
   node used, so the land loop's own comparison cannot miss it. */
function choiceNamed(question, want) {
  const choices = Array.isArray(question.choices) ? question.choices : [];
  return choices.find((choice) => String(choice).toLowerCase() === want) || want;
}

/* Two taps, not a timer. The first arms; the confirm row it reveals begins
   with the warning sentence and puts Cancel where the arm button just was, so
   the pixel under a thumb that was only scrolling is never the irreversible
   one. Nothing is disabled and nothing counts down, so an operator who means
   it is two deliberate taps away rather than made to wait. */
function renderStakes(row, question) {
  const r = row.refs;
  /* Keep consultation outside the rebuilt approval controls. */
  row.insertBefore(r.consultBox, r.stakes.nextSibling);
  const armed = row.dataset.armed === "1";
  const ja = question.merge_target?.language === "ja";
  const label = (en, jp) => ja ? jp : en;
  const target = question.merge_target;
  clear(r.stakes);
  if (target) r.stakes.append(el("p", { class: "hint", text: `${target.pr} · ${target.head}` }));

  r.stakes.append(el("p", { class: "stakes-what", text: label(
    "Merging closes this run: the branch goes into the base branch and magi has no undo for it.",
    "マージすると、この変更がベース branch に入り実行が完了します。元に戻す操作はありません。",
  ) }));

  if (armed) {
    const cancel = el("button", {
      class: "btn btn-quiet", type: "button", text: label("Cancel", "キャンセル"),
      onclick: () => { row.dataset.armed = ""; renderStakes(row, question); },
    });
    r.stakes.append(el("div", { class: "stakes-confirm" },
      el("p", { class: "stakes-warn", text: label("Confirm this reviewed head, including outstanding findings. Tapping merge now merges it.", "未解決の指摘と表示 head を確認しました。この head をマージします。") }),
      el("div", { class: "stakes-row" },
        cancel,
        el("button", {
          class: "btn btn-gold", type: "button", text: label("Yes, merge now", "確認した head をマージする"),
          onclick: () => answerQuestion(question.id, { choice: choiceNamed(question, "merge") }, row),
        }),
      ),
    ));
    /* The caret lands on Cancel, never on the button that merges: a stray
       Enter after arming must not be the last thing that happens. */
    requestAnimationFrame(() => cancel.focus({ preventScroll: true }));
  } else {
    r.stakes.append(el("button", {
      class: "btn btn-gold stakes-arm", type: "button", text: label("Merge this pull request\u2026", "指摘を確認して、この head のマージを承認…"),
      onclick: () => { row.dataset.dismissArmed = ""; row.dataset.withdrawArmed = ""; row.dataset.armed = "1"; renderStakes(row, question); },
    }));
  }

  /* Hold is the safe answer, so it keeps a full target and a real edge
     instead of being demoted to a text link nobody can hit. */
  const holdBlock = el("div", { class: "stakes-action" });
  r.stakes.append(holdBlock);
  holdBlock.append(el("button", {
    class: "btn btn-quiet stakes-hold", type: "button", text: label(target ? "Hold decision and stop work" : "Hold \u2014 do not merge", "判断を保留して作業を停止"),
    onclick: () => answerQuestion(question.id, { choice: choiceNamed(question, "hold") }, row),
  }));

  holdBlock.append(el("p", { class: "hint", text: label("Hold leaves the PR open and stops work. It does not request repairs.", "保留は PR を開いたまま作業を止めます。修復や再レビューは行いません。") }));
  const replacements = [];
  for (const choice of Array.isArray(question.choices) ? question.choices : []) {
    const name = String(choice).toLowerCase();
    if (name === "merge" || name === "hold") continue;
    if (name.startsWith("reimplement:")) { replacements.push(choice); continue; }
    if (name === "dismiss: end obsolete approval without changing pr") {
      const block = el("div", { class: "stakes-action" });
      r.stakes.append(block);
      if (row.dataset.dismissArmed === "1") {
        const cancel = el("button", { class: "btn btn-quiet", type: "button", text: label("Cancel dismissal", "終了をキャンセル"),
          onclick: () => { row.dataset.dismissArmed = ""; renderStakes(row, question); } });
        block.append(el("p", { class: "stakes-warn", text: label("This approval is obsolete or superseded. End its old execution and pending approval? The PR is unchanged, no merge is authorized, and history is retained. A later attempt is unaffected.", "この承認は不要、または別の実装で完了しています。古い実行と承認待ちを終了しますか？ マージせず、PR は変更せず、履歴は残します。後続の実行には影響しません。") }), cancel,
          el("button", { class: "btn", type: "button", text: label("Confirm: end obsolete approval; PR unchanged", "確認：古い承認を終了（PR は変更しない）"),
            onclick: () => answerQuestion(question.id, { choice }, row) }));
        requestAnimationFrame(() => cancel.focus({ preventScroll: true }));
      } else {
        block.append(el("button", { class: "btn", type: "button", text: label("End obsolete approval (no merge; PR unchanged)…", "古い承認を終了（マージしない・PR は変更しない）…"),
          onclick: () => { row.dataset.armed = ""; row.dataset.withdrawArmed = ""; row.dataset.dismissArmed = "1"; renderStakes(row, question); } }));
      }
      continue;
    }
    if (name === "withdraw: close pr and end task") {
      const withdrawBlock = el("div", { class: "stakes-action" });
      r.stakes.append(withdrawBlock);
      if (row.dataset.withdrawArmed === "1") {
        const cancel = el("button", { class: "btn btn-quiet", type: "button", text: label("Cancel withdrawal", "取り下げをキャンセル"),
          onclick: () => { row.dataset.withdrawArmed = ""; renderStakes(row, question); } });
        withdrawBlock.append(el("p", { class: "stakes-warn", text: label("Close this PR and terminate this task? History is retained; no replacement starts.", "この PR を閉じてタスクを終了しますか？ 履歴は残り、再実装は始まりません。") }), cancel,
          el("button", { class: "btn", type: "button", text: label("Confirm: close PR and end task", "確認：PR を閉じてタスクを終了"),
            onclick: () => answerQuestion(question.id, { choice }, row) }));
        requestAnimationFrame(() => cancel.focus({ preventScroll: true }));
      } else {
        withdrawBlock.append(el("button", { class: "btn", type: "button", text: label("Withdraw: close PR and end task…", "取り下げ：PR を閉じてタスクを終了…"),
          onclick: () => { row.dataset.dismissArmed = ""; row.dataset.armed = ""; row.dataset.withdrawArmed = "1"; renderStakes(row, question); } }));
      }
      continue;
    }
    const repair = name === "fix findings and re-review";
    const actionBlock = el("div", { class: "stakes-action" });
    r.stakes.append(actionBlock);
    actionBlock.append(el("button", {
      class: "btn", type: "button", text: repair && target ? label("Fix findings and re-review", "指摘を修正して再レビュー") : choice,
      onclick: () => answerQuestion(question.id, { choice }, row),
    }));
    if (repair) actionBlock.append(el("p", { class: "hint", text: label("Run one repair and bounded re-review on this PR. This does not approve a merge; updated review and gate results require a fresh decision.", "同じ PR・branch で指摘を修正し、回数を制限して再レビューします。マージは承認せず、結果を見て改めて判断します。") }));
  }
  if (!replacements.length && target) {
    r.stakes.append(el("div", { class: "stakes-action" },
      el("button", { class: "btn", type: "button", disabled: true,
        text: label("Reimplement: no configured agent available", "再実装：選択できる agent が未設定") })));
  }
  if (replacements.length) {
    const select = el("select", { class: "stakes-agent-select", "aria-label": label("Implementer agent for replacement", "再実装を担当する agent") },
      el("option", { value: "", text: label("Select implementer…", "担当 agent を選択…") }),
      ...replacements.map(choice => el("option", { value: choice, text: choice.slice("reimplement:".length) })));
    select.value = row.dataset.replacementChoice || "";
    select.addEventListener("change", () => { row.dataset.replacementChoice = select.value; });
    const start = el("button", { class: "btn", type: "button", text: label("Reimplement with selected agent", "選択した agent で再実装"),
      onclick: () => {
        if (replacements.includes(select.value)) answerQuestion(question.id, { choice: select.value }, row);
      } });
    r.stakes.append(el("div", { class: "stakes-action" },
      el("div", { class: "stakes-agent-row" }, select, start),
      el("p", { class: "hint", text: label("Closes the old PR and retires its execution before a new attempt and PR. Only the selected implementer may implement; if unavailable or quota-limited, the task is held without substitution.", "旧実行を終了し、旧 PR の閉鎖を確認してから、新しい attempt・PR で再実装します。選択 agent が利用不能・上限到達なら代替せず保留します。") })));
  }
}

/* ---- question card ----------------------------------------------------- *
 * Reconciled rather than rebuilt, because the free-text box may hold a
 * half-typed answer: an SSE tick arriving mid-sentence must not throw it
 * away. */
function createAskCard() {
  const chipSlot = el("span");
  const whenSlot = el("time", { class: "ask-when" });
  /* tabindex -1 so the ask bar can put the caret on the question it sent the
     operator here to answer, instead of on the top of the document. */
  const summary = el("h2", { class: "ask-summary", tabindex: "-1" });
  const runLink = el("a", { class: "ask-seat" });
  const node = el("span");
  const seat = el("span", { class: "ask-seat" });
  const where = el("div", { class: "ask-where" }, runLink, node, seat);
  const detail = el("div");
  const hint = el("p", { class: "hint" });
  const choices = el("div", { class: "choices" });
  const text = el("textarea", { rows: "4", "aria-label": "Your answer" });
  const send = el("button", { class: "btn btn-gold", type: "button", text: "Send answer" });
  const free = el("div", { class: "ask-free" }, text, send);
  const error = el("p", { class: "form-error", role: "alert" });
  const answerLabel = el("span", { class: "answer-label" });
  const answerText = el("p", { class: "answer-text" });
  const answer = el("div", { class: "answer" }, answerLabel, answerText);
  const note = el("p", { class: "panel-note" });
  /* Both are always present and hidden until they apply, so reconciling a
     card never has to move a node the operator is mid-tap on. */
  const band = el("p", { class: "stakes-band" });
  const panelBox = el("div", { class: "ask-panel" });
  const stakes = el("div", { class: "stakes" });

  /* The round trip: every turn after the question itself, oldest first, and a
     box to add one without deciding anything. */
  const thread = el("ol", { class: "ask-thread" });
  const waitingNote = el("p", { class: "ask-waiting" });
  const sayText = el("textarea", { rows: "3", "aria-label": "Ask the agent back" });
  const saySend = el("button", { class: "btn", type: "button", text: "Ask back" });
  const sayBox = el("div", { class: "ask-say" },
    el("label", { class: "ask-say-label", text: "Not ready to decide? Ask back instead:" }),
    sayText, saySend);
  /* Not one of the question's choices: a separate action, shown only when the
     server says the question's task came from a chat (`origin_chat`). */
  const consultBtn = el("button", { class: "btn ask-consult", type: "button", text: "Ask the chat agent" });
  const chatLink = el("a", { class: "btn btn-quiet ask-chat-link", text: "Open chat" });
  const consultBox = el("div", { class: "ask-consult-box" }, consultBtn, chatLink);

  const identity = createQuestionIdentity();
  const row = el("li", { class: "ask" },
    band,
    el("div", { class: "ask-top" }, chipSlot, whenSlot), identity,
    /* The panel sits above the prose: when there is one, it is the case for
       the decision and the detail is the footnote. */
    summary, where, panelBox, detail, thread, hint, waitingNote, stakes, choices, free, consultBox, sayBox, error, answer, note,
  );
  row.refs = { identity, chipSlot, whenSlot, summary, runLink, node, seat, where, detail,
               hint, choices, text, send, free, error, answerLabel, answerText, answer, note,
               band, panelBox, stakes, thread, waitingNote, sayText, saySend, sayBox,
               consultBtn, consultBox, chatLink };
  return row;
}

/* All posting text is assigned to textContent. Pair markers live outside the
   text fragments and never become part of the original or fallback payload. */
function renderPostingComparison(parent, view) {
  const before = el("div");
  renderMd(before, view.before_md);
  parent.append(before);
  for (const field of view.fields) {
    const section = el("section", { class: "posting-comparison" });
    section.append(el("h3", { text: field.name }));
    const pairNode = (tag, id) => {
      const node = el(tag, { class: "posting-pair" });
      node.style.setProperty("--pair-hue", String(((id - 1) * 137.508 + 25) % 360));
      return node;
    };
    const marker = id => el("span", { class: "posting-marker", text: `#${id}` });
    const rules = el("ul", { class: "posting-rules" });
    for (const [id, explanation] of field.pairs) {
      const rule = pairNode("li", id);
      rule.append(marker(id), document.createTextNode(` ${explanation}`));
      rules.append(rule);
    }
    section.append(rules);
    for (const [label, fragments] of [["ORIGINAL", field.original], ["FALLBACK · use fallback", field.changed]]) {
      const heading = el("p", { class: "posting-label", text: label });
      if (field.replacement_group) {
        const group = field.replacement_group;
        const badge = id => {
          const node = pairNode("span", id);
          node.append(marker(id));
          return node;
        };
        heading.append(document.createTextNode(" · whole-field replacement "), badge(group.id));
        if (fragments === field.changed) {
          heading.append(document.createTextNode(" · includes original triggers "));
          for (const id of group.triggers) heading.append(badge(id));
        }
      }
      section.append(heading);
      const pre = el("pre", { class: "posting-text" });
      let content = pre;
      if (field.replacement_group && fragments === field.original) {
        // The language rule replaces the entire original, including any
        // individually marked sensitive triggers nested inside this group.
        content = pairNode("span", field.replacement_group.id);
        content.append(marker(field.replacement_group.id));
        pre.append(content);
      }
      for (const fragment of fragments) {
        if (fragment.pair == null) {
          content.append(document.createTextNode(fragment.text));
        } else {
          const span = pairNode("span", fragment.pair);
          span.append(marker(fragment.pair));
          span.append(el("span", { text: fragment.text }));
          if (fragment.text === "") span.append(el("span", { class: "posting-removed", text: " (removed)" }));
          content.append(span);
        }
      }
      section.append(pre);
    }
    parent.append(section);
  }
  const after = el("div");
  renderMd(after, view.after_md);
  parent.append(after);
}

function updateQuestionOrigin(row, question) {
  const r = row.refs;
  const open = question.status === "open";
  const hasChat = typeof question.origin_chat === "string" && question.origin_chat !== "";
  const canConsult = open && hasChat && question.can_consult_chat === true;
  show(r.consultBox, hasChat);
  show(r.consultBtn, canConsult);
  show(r.chatLink, hasChat);
  setAttr(r.chatLink, "href", hasChat ? `#/chat/${encodeURIComponent(question.origin_chat)}` : null);
  setText(r.chatLink, question.origin_chat_closed ? "Open chat (closed)" : "Open chat");
  r.consultBtn.disabled = Boolean(question.consult) || r.consultPending === true;
  setText(r.consultBtn, question.consult
    ? "Asked the chat agent"
    : question.origin_chat_closed ? "Reopen chat and ask" : "Ask the chat agent");
  r.consultBtn.onclick = () => consultChat(question.id, row);
}

function renderQuestionOrigins() {
  const questions = new Map((state.questions || []).map(question => [question.id, question]));
  for (const row of document.querySelectorAll(".ask")) {
    const question = questions.get(row.dataset.questionId);
    if (question) updateQuestionOrigin(row, question);
  }
}

function updateAskCard(row, question, { compact = false } = {}) {
  const r = row.refs;
  updateQuestionIdentity(r.identity, question.id);
  row.dataset.questionId = question.id;
  const status = String(question.status || "open");
  const open = status === "open" && question.can_answer !== false;
  const choices = (Array.isArray(question.choices) ? question.choices : [])
    .filter(choice => !question.choice_effects || !!question.choice_effects[choice]);

  /* The land loop's approval question. It is detected here rather than
     styled by the server, because the client is what knows the difference
     between a card that can be tapped through and one that cannot. */
  const merge = isMergeQuestion(question);
  setAttr(row, "data-state", status);
  setAttr(row, "data-stakes", merge ? "merge" : null);
  setText(r.band, merge
    ? (open ? "Irreversible \u00b7 this merges the pull request" : "Merge decision")
    : "");
  show(r.band, merge);

  setChip(r.chipSlot, status, QUESTION_STATUS);

  const settledAt = !open && question.answered_at ? question.answered_at : question.asked_at;
  const at = when(settledAt);
  setText(r.whenSlot, `${!open && question.answered_at ? "answered" : "asked"} ${at.text}`);
  setAttr(r.whenSlot, "datetime", settledAt || null);
  setAttr(r.whenSlot, "title", at.title);

  setText(r.summary, question.summary || firstLine(question.detail) || `question ${shortId(question.id)}`);

  // A conductor / triage question's `run` is a task id: link the task page.
  const runIsTask = Boolean(question.run_is_task);
  setAttr(r.runLink, "href", runIsTask
    ? `#/tasks/${encodeURIComponent(question.run)}`
    : `#/runs/${question.run}`);
  setText(r.runLink, `${runIsTask ? "task" : "run"} ${shortId(question.run)}`);
  show(r.runLink, Boolean(question.run) && !compact);
  setText(r.node, question.node ? `node ${question.node}` : "");
  show(r.node, Boolean(question.node));
  setText(r.seat, question.seat ? `seat ${question.seat}` : "");
  show(r.seat, Boolean(question.seat));
  separate(r.where);

  renderPanel(row, question);

  /* The round trip after the question itself: the owner talking back, the
     agent replying. `waiting_on_agent` names the one state nothing about
     `status` can - the question is still open, but nobody is waiting on the
     owner right now, they are waiting on the agent's `magi ask --thread`. */
  const waitingOnAgent = open && question.waiting_on_agent === true;
  setAttr(row, "data-waiting-agent", waitingOnAgent ? "1" : null);

  const turns = Array.isArray(question.thread) ? question.thread : [];
  const threadKey = turns.map((t) => (t.note ? "n" : "-")).join("") + ":" + turns.length;
  if (row.dataset.threadKey !== threadKey) {
    row.dataset.threadKey = threadKey;
    clear(r.thread);
    for (const turn of turns) {
      const isAgent = turn.who === "agent";
      const at = when(turn.at);
      r.thread.append(el("li", { class: "ask-turn", "data-who": isAgent ? "agent" : "operator" },
        el("span", { class: "ask-turn-who", text: isAgent ? "Agent" : "You" }),
        el("time", { class: "ask-turn-when", datetime: turn.at, title: at.title, text: at.text }),
        mdBlock("ask-turn-body", (question.thread_bodies_md || [])[turns.indexOf(turn)]),
        turn.note
          ? el("div", { class: "ask-turn-note" },
              el("span", { class: "ask-turn-note-label", text: "Deputy's note" }),
              mdBlock("ask-turn-note-body", ((question.thread_notes_md || [])[turns.indexOf(turn)]) || []))
          : null,
      ));
    }
  }
  show(r.thread, turns.length > 0);

  /* Delivery availability is shared with server-side text admission. Decision
     choices retain their own authorization when no recipient can reply. */
  const delivery = question.text_delivery;
  const textUnavailable = delivery?.state === "unavailable";
  const choicesLocked = waitingOnAgent && !textUnavailable;
  let waitingText = delivery?.message || "";
  const undeliveredText = (question.thread || []).slice(question.delivered_turns || 0)
    .some((turn) => turn.who === "operator");
  if (undeliveredText && textUnavailable) {
    waitingText += question.merge_target?.language === "ja"
      ? " 以前のメッセージは保存されていますが、未配送です。"
      : " Previously saved messages remain recorded and undelivered.";
  }
  setText(r.waitingNote, waitingText);
  show(r.waitingNote, waitingText !== "");

  r.saySend.onclick = () => sayToQuestion(question.id, r.sayText.value, row);
  show(r.sayBox, open);
  updateQuestionOrigin(row, question);
  r.sayText.disabled = waitingOnAgent || textUnavailable;
  r.saySend.disabled = waitingOnAgent || textUnavailable;

  /* The detail is immutable for a given question, so it is parsed once. An
     open question shows it outright — it is the case for the decision. A
     settled one folds it away, so the record does not push the next open
     question off a 390px screen. */
  const detail = typeof question.detail === "string" ? question.detail.trim() : "";
  const key = `${open ? "open" : "settled"}:${detail.length}`;
  if (row.dataset.detailKey !== key) {
    row.dataset.detailKey = key;
    clear(r.detail);
    if (detail) {
      const body = el("div", { class: "md" });
      if (question.posting_view) renderPostingComparison(body, question.posting_view);
      else renderMd(body, question.detail_md);
      r.detail.append(open
        ? body
        : el("details", { class: "advanced" }, el("summary", { text: "Context" }), body));
    }
  }
  show(r.detail, detail !== "");

  /* The choice set is keyed with the treatment as well, so a question that
     turns out to be a merge approval cannot keep a row of plain buttons. */
  const choiceKey = `${merge ? "merge" : "plain"}:${choices.join("\u0000")}:${JSON.stringify(question.choice_effects || {})}`;
  if (row.dataset.choiceKey !== choiceKey) {
    row.dataset.choiceKey = choiceKey;
    row.dataset.armed = "";
    row.dataset.withdrawArmed = "";
    row.dataset.dismissArmed = "";
    row.dataset.replacementChoice = "";
    clear(r.choices);
    clear(r.stakes);
    if (merge) {
      renderStakes(row, { ...question, choices });
      for (const choice of choices) {
        if (question.choice_effects?.[choice]) r.stakes.append(el("p", {
          class: "muted", text: `${choice}: ${question.choice_effects[choice]}`,
        }));
      }
    } else {
      for (const choice of choices) {
        const btn = el("button", {
          class: "btn", type: "button", text: choice,
          onclick: () => answerQuestion(question.id, { choice }, row),
        });
        const effect = question.choice_effects?.[choice];
        r.choices.append(el("div", { class: "choice-item" },
          btn,
          effect ? el("span", { class: "choice-effect", text: effect }) : null,
        ));
      }
    }
  }
  r.send.onclick = () => answerQuestion(question.id, { text: r.text.value }, row);

  setText(r.hint, !open || waitingOnAgent
    ? ""
    : merge
      ? "Read the panel, then decide. Nothing merges until you say so twice."
      : choices.length
        ? "Pick a choice to apply its listed effect."
        : "No options were offered \u2014 answer in your own words.");
  show(r.hint, open && !waitingOnAgent);
  show(r.stakes, open && merge);
  show(r.choices, open && !merge && choices.length > 0);
  show(r.free, open && choices.length === 0);
  show(r.error, open && !r.error.hidden && r.error.textContent !== "");

  // A consultation leaves merge decisions with the owner. Otherwise, while
  // the agent has not replied yet, deciding is not an option: the
  // controls stay visible - the owner can still see what was on offer - but
  // disabled, with `waitingNote` above saying why.
  r.text.disabled = choicesLocked;
  r.send.disabled = choicesLocked;
  for (const btn of r.choices.querySelectorAll("button")) btn.disabled = choicesLocked && !(merge && question.consult);
  for (const btn of r.stakes.querySelectorAll("button")) btn.disabled = choicesLocked && !(merge && question.consult);

  const given = question.answer && typeof question.answer === "object" ? question.answer : null;
  const value = given
    ? typeof given.choice === "string" ? given.choice : typeof given.text === "string" ? given.text : ""
    : "";
  if (value) {
    const decided = when(question.answered_at);
    setText(r.answerLabel, `Decided ${decided.text}`);
    setAttr(r.answerLabel, "title", decided.title);
    setText(r.answerText, value);
  }
  show(r.answer, Boolean(value));

  setText(r.note, question.history_only
    ? "Saved reply is history, not a new approval. Check the decision inquiry for effect evidence or explicit settlement."
    : status === "abandoned"
    ? "The run ended before this was answered, so nothing acted on it."
    : row.dataset.raced === "1"
      ? "This was answered elsewhere while you had it open. The recorded answer is above."
      : "");
  if (question.history_only) r.note.append(" ", el("a", { class: "text-link", href: "#/decisions", text: "Back to pending decisions" }));
  show(r.note, r.note.textContent !== "");
}

/* A 409 is not a failure worth a dialog: it means the operator answered from
   the terminal, or a second phone got there first. What matters is the answer
   that was actually recorded, so the list is refetched and the question is
   shown as settled with a line saying why it changed under them. */
async function answerQuestion(id, body, row) {
  const r = row.refs;
  /* Only the answer controls are locked while the answer is in flight. The
     panel's own controls are not part of the decision, and one of them is
     deliberately disabled when the panel failed to load — re-enabling it
     here would offer a full-screen view of something that is not there. */
  const buttons = [...row.querySelectorAll("button")].filter((b) => !b.closest(".ask-panel") && !b.closest(".ask-consult-box") && !b.closest(".question-identity"));
  const value = typeof body.choice === "string" ? body.choice : String(body.text || "");

  if (!value.trim()) {
    setText(r.error, "An answer cannot be empty.");
    show(r.error, true);
    r.text.focus();
    return;
  }

  show(r.error, false);
  for (const button of buttons) button.disabled = true;

  try {
    reflectQuestion(await withPending(buttons, () => postJson(API.answer(id), body)));
    announce(`Answered: ${value.trim()}`);
    ok();
  } catch (error) {
    if (error.status === 409) {
      row.dataset.raced = "1";
      announce("That question had already been answered.");
      await loadQuestions();
      return;
    }
    if (error.status === 422) {
      await loadQuestions();
      setText(r.error, error.message);
      show(r.error, true);
      return;
    }
    setText(r.error, error.message);
    show(r.error, true);
  }
  for (const button of buttons) button.disabled = false;
}

/* Talk back without deciding anything: `POST /api/questions/{id}/say`, the
   phone's half of the round trip `magi ask --thread` completes from the
   agent's side. Same 409 handling as `answerQuestion` - answered or abandoned
   from elsewhere between the list and the tap reads as settled, not as an
   error the operator has to parse. */
async function sayToQuestion(id, text, row) {
  const r = row.refs;
  const value = String(text || "").trim();
  if (!value) {
    r.sayText.focus();
    return;
  }

  r.sayText.disabled = true;
  r.saySend.disabled = true;
  try {
    const said = await postJson(API.questionSay(id), { body: value });
    reflectQuestion(said);
    r.sayText.value = "";
    announce(said.text_delivery?.message || "Sent. Waiting for the agent to reply.");
    ok();
  } catch (error) {
    if (error.status === 409) {
      row.dataset.raced = "1";
      announce("That question was already settled.");
      await loadQuestions();
      return;
    }
    if (error.status === 422) await loadQuestions();
    setText(r.error, error.message);
    show(r.error, true);
    if (error.status === 422) return; // Keep the draft and refreshed availability.
    r.sayText.disabled = false;
    r.saySend.disabled = false;
  }
}

/* Hand the question to the chat it came from: `POST /api/questions/{id}/consult`.
   The question stays open; the chat agent answers it or asks the owner there. */
async function consultChat(id, row) {
  const r = row.refs;
  if (r.consultPending) return;
  r.consultPending = true;
  r.consultBtn.disabled = true;
  try {
    const said = await postJson(API.questionConsult(id), {});
    reflectQuestion(said);
    announce("Sent to the chat (reopened if it was closed). It stays open until the chat or you answer it.");
    ok();
  } catch (error) {
    if (error.status === 409) {
      announce(error.message);
      await loadQuestions();
      return;
    }
    setText(r.error, error.message);
    show(r.error, true);
  } finally {
    r.consultPending = false;
    const current = (state.questions || []).find(question => question.id === id);
    if (current) updateQuestionOrigin(row, current);
  }
}

/* Show the answer without waiting for the stream to confirm it, including in
   the runs list: the run stops reading as blocked-on-you the moment it stops
   being blocked on you. */
function reflectQuestion(question) {
  if (!question || typeof question !== "object" || !question.id) return;
  state.questions = sortQuestions([
    question,
    ...(state.questions || []).filter((q) => q.id !== question.id),
  ]);
  renderQuestions();
  renderAskBar();
  renderRuns();
  if (state.route.name === "run" && state.detail.run) renderRunDetail();
}

/* ---- ask bar and indicators -------------------------------------------- */

/* The band never renders when there is nothing to answer. A permanent "no
   questions" strip would train the operator to look straight past the place a
   real one appears, which is the one failure this feature cannot survive. */
function renderAskBar() {
  const bar = $("ask-bar");
  const count = needsOwnerCount();
  const open = needsOwnerQuestions();

  show(bar, count > 0);
  renderIndicators(count);
  if (count === 0) return;

  setText(bar.querySelector(".ask-bar-count"), count === 1
    ? "An agent is waiting on your decision"
    : `${count} agents are waiting on your decision`);

  /* The oldest one is quoted, because it is the one that has been blocking
     longest; the list is newest-first, so that is the last of them. */
  const oldest = open.length ? open[open.length - 1] : null;
  const line = bar.querySelector(".ask-bar-summary");
  setText(line, oldest ? oldest.summary || "" : "");
  show(line, Boolean(oldest && oldest.summary));
}

function renderIndicators(count) {
  for (const id of ["ask-badge-rail", "ask-badge-dock"]) {
    const badge = $(id);
    if (!badge) continue;
    setText(badge, count > 99 ? "99+" : String(count));
    show(badge, count > 0);
  }
  for (const link of document.querySelectorAll('[data-nav="questions"]')) {
    setAttr(link, "aria-label", count > 0 ? `Questions, ${count} unanswered` : "Questions");
  }
  renderTitle();
}

/* The count rides on the document title as well, because a phone with the
   deck open in a background tab shows the title in the tab strip and in the
   app switcher — which is the only notification channel this UI has. */
function renderTitle() {
  const count = needsOwnerCount();
  const base = state.route.name === "queue"
    ? "Backlog \u2014 magi"
    : state.route.name === "dependencies"
      ? "Dependencies \u2014 magi"
    : state.route.name === "stats"
      ? "Stats \u2014 magi"
      : state.route.name === "settings"
      ? "Settings \u2014 magi"
      : state.route.name === "decisions"
      ? "Pending decisions \u2014 magi"
      : state.route.name === "questions"
        ? "Questions \u2014 magi"
        : state.route.name === "talks"
          ? "Chat \u2014 magi"
          : state.route.name === "talk"
            ? `Chat ${shortId(state.route.id)} \u2014 magi`
            : state.route.name === "run"
              ? `Run ${shortId(state.route.id)} \u2014 magi`
              : state.route.name === "task"
                ? `Task ${shortId(state.route.id)} \u2014 magi`
                : "magi \u2014 observation deck";
  document.title = count > 0 ? `(${count}) ${base}` : base;
}

function renderQuestions() {
  const list = $("questions-list");
  const questions = state.questions;

  if (questions === null) {
    setText($("questions-count"), "Loading\u2026");
    return;
  }

  const open = openQuestions().length;
  const settled = questions.length - open;
  setText($("questions-count"), questions.length === 0
    ? "Nothing asked yet"
    : open === 0
      ? `nothing open \u00b7 ${plural(settled, "decision on record", "decisions on record")}`
      : [`${plural(open, "question is blocking a run", "questions are blocking runs")}`,
         settled ? `${settled} on record` : null].filter(Boolean).join(" \u00b7 "));

  show($("questions-empty"), questions.length === 0);
  syncList(list, questions, (q) => q.id, createAskCard, (row, q) => updateAskCard(row, q));
  consumeQuestionFocus();
}

let questionFocus = null;
function consumeQuestionFocus() {
  if (!questionFocus || state.route.name !== "questions" || state.route.id !== questionFocus) return;
  const row = [...$("questions-list").querySelectorAll(".ask")].find((node) => node.dataset.questionId === questionFocus);
  if (!row) return;
  questionFocus = null; // Only explicit navigation may focus; refresh never does.
  focusFirstAsk();
}

/* The operator followed the band here to answer one specific thing; leaving
   the caret at the top of the document would make them find it again. */
function focusFirstAsk() {
  const active = document.activeElement;
  const id = state.route.id;
  requestAnimationFrame(() => {
    if (state.route.name !== "questions" || state.route.id !== id) return;
    // Hiding the previous view can clear its focused link on the next layout.
    // That browser blur is not an operator focus change.
    if (document.activeElement !== active &&
        !(document.activeElement === document.body && active?.closest("[hidden]"))) return;
    const list = $("questions-list");
    const target = id
      ? [...list.querySelectorAll(".ask")].find((row) => row.dataset.questionId === id)
      : null;
    const first = id ? target?.querySelector(".ask-summary")
      : list.querySelector('.ask[data-state="open"] .ask-summary');
    if (first) {
      first.focus({ preventScroll: true });
      if (target) target.scrollIntoView({ block: "center" });
    }
  });
}

/* When the standing chat's agent times out, fails or runs out of quota, the
   server still records the exchange and writes the failure as an agent turn
   whose body begins with `magi: `. That is magi speaking, not the model, and
   it must not be read as an answer to the operator's question — so it is
   drawn as a third kind of turn. */
const MAGI_PREFIX = "magi: ";
function turnWho(turn) {
  if (turn.sender === "magi") return "system";
  if (turn.sender === "operator") return "operator";
  if (turn.sender === "external") return "external";
  if (turn.sender === "persona") return "agent";
  if (turn.posted_by) return "system";
  if (turn.who === "agent" && String(turn.body || "").startsWith(MAGI_PREFIX)) return "system";
  return turn.who === "operator" ? "operator" : "agent";
}

/* ---- one conversation -------------------------------------------------- */
/* A persona avatar. The URL is built by the server (never an icon path or data
   URI from the config). If it fails to load, retry once with the built-in
   image, then hide the picture: it is decoration and must not break the page
   or loop. */
function avatarImg(cls) {
  const img = el("img", { class: `persona-avatar ${cls}`, alt: "" });
  img.hidden = true;
  img.decoding = "async";
  img.addEventListener("error", () => {
    if (!img.dataset.fellBack && img.dataset.src) {
      img.dataset.fellBack = "1";
      img.src = `${img.dataset.src}&builtin=1`;
    } else {
      img.hidden = true;
    }
  });
  return img;
}

function setAvatar(img, url) {
  if (!url) { img.hidden = true; return; }
  if (img.dataset.src !== url) {
    img.dataset.src = url;
    delete img.dataset.fellBack;
    img.src = url;
  }
  img.hidden = false;
}

function createTurnRow() {
  const avatar = avatarImg("turn-avatar");
  const who = el("span", { class: "turn-who" });
  const body = el("div", { class: "turn-body" });
  const attachments = el("div", { class: "turn-attachments" });
  const reply = el("div", { class: "turn-reply" });
  const actions = el("div", { class: "turn-actions" });
  const at = el("time", { class: "turn-at" });
  const row = el("li", { class: "turn" }, avatar, who, reply, body, attachments, at, actions);
  row.refs = { avatar, who, reply, body, attachments, at, actions };
  return row;
}

function attachmentUrl(conversationId, att) {
  return API.talkAttachment(conversationId, att.id);
}

function renderNoticeDisplay(display, md) {
  const box = el("div", { class: "notification-facts" });
  box.append(Array.isArray(md) ? mdBlock("notification-prose", md)
    : linkify(el("p", { class: "turn-text" }), display.facts));
  if (display.task) box.append(el("a", { class: "text-link", href: `#/tasks/${encodeURIComponent(display.task)}`, text: "Task" }));
  if (display.run) box.append(" · ", el("a", { class: "text-link", href: `#/runs/${encodeURIComponent(display.run)}`, text: "Run" }));
  if (display.output) box.append(el("details", {},
    el("summary", { text: "Output" }), el("pre", { class: "talk-pending-text", text: display.output })));
  return box;
}

function updateTurnIdentity(row, kind, item) {
  const r = row.refs;
  setAvatar(r.avatar, kind === "agent" ? item.personaAvatar
    : kind === "external" ? "" : kind === "operator" ? item.operatorAvatar : (item.magiAvatar || magiIconState.avatar));
  setText(r.who, kind === "operator" ? (item.operatorName || "YOU")
    : kind === "external" ? "External" : kind === "system" ? "MAGI" : (item.personaName || "AGENT"));
  const action = r.actions.firstElementChild;
  if (action) setAttr(action, "aria-label", `Reply to ${r.who.textContent}`);
  if (row.replyQuote && r.reply.firstElementChild) {
    const reply = row.replyQuote;
    setText(r.reply.firstElementChild, `${reply.sender === "external" ? "External" : reply.sender === "magi" ? "MAGI" : reply.who === "operator" ? (item.operatorName || "YOU") : (item.personaName || "AGENT")}: ${reply.excerpt}`);
  }
}

function updateTurnRow(row, item) {
  const r = row.refs;
  const turn = item.turn;
  const kind = turnWho(turn);
  const body = String(turn.display ? turn.display.facts : (turn.body || ""));

  setAttr(row, "data-who", kind);
  updateTurnIdentity(row, kind, item);

  /* Build prose when its display representation changes. Agent replies and
     MAGI notification facts are parsed server-side and rendered as
     nodes, never as markup: the rule that no API data is ever assigned as
     HTML holds everywhere outside the sandboxed panel frame, and a model that
     writes a script tag into a fence has to see the characters of one. */
  const key = JSON.stringify([kind, body, turn.display, item.noticeMd, item.md]);
  if (row.dataset.turnKey !== key) {
    row.dataset.turnKey = key;
    clear(r.body);
    if (turn.display) {
      r.body.append(renderNoticeDisplay(turn.display, item.noticeMd));
    } else if (kind === "agent" || (turn.sender === "magi" && Array.isArray(item.noticeMd))) {
      const div = el("div", { class: "md" });
      renderMd(div, kind === "agent" ? item.md : item.noticeMd);
      r.body.append(div);
    } else {
      r.body.append(el("p", {
        class: "turn-text",
        text: kind === "system" && body.startsWith(MAGI_PREFIX) ? body.slice(MAGI_PREFIX.length) : body,
      }));
    }
  }

  /* Images already attached to this turn - distinct from the pending row the
     composer shows before Send, and rebuilt only when the set actually
     changes, on the same append-only reasoning the body gets above. */
  const atts = Array.isArray(turn.attachments) ? turn.attachments : [];
  const attKey = atts.map((a) => a.id).join(",");
  if (r.attachments.dataset.attKey !== attKey) {
    r.attachments.dataset.attKey = attKey;
    clear(r.attachments);
    for (const att of atts) {
      const url = attachmentUrl(item.conversationId, att);
      const name = String(att.name || "attachment");
      const thumb = el("button", {
        class: "turn-thumb", type: "button",
        "aria-label": `Open ${name} at full size`,
        onclick: () => showAttachment(url, name),
      }, el("img", { src: url, alt: "", loading: "lazy" }));
      r.attachments.append(thumb);
    }
  }

  row.replyQuote = turn.reply;
  clear(r.reply);
  clear(r.actions);
  if (item.replyTarget) {
    row.id = `talk-message-${item.replyTarget.turn}-${item.replyTarget.message}`;
    r.actions.append(el("button", { class: "btn btn-quiet", type: "button", text: "Reply",
      "aria-label": `Reply to ${r.who.textContent}`,
      onclick: () => {
        state.talkReply = { id: item.conversationId, target: item.replyTarget,
          who: r.who.textContent, excerpt: Array.from(body).slice(0, 240).join("") || `${atts.length} attachment(s)` };
        renderTalkReply();
        $("f-talk-say").focus();
      } }));
  }
  if (turn.reply) {
    const reply = turn.reply;
    r.reply.append(el("button", { class: "reply-quote", type: "button",
      text: `${reply.sender === "external" ? "External" : reply.sender === "magi" ? "MAGI" : reply.who === "operator" ? (item.operatorName || "YOU") : (item.personaName || "AGENT")}: ${reply.excerpt}`,
      onclick: () => {
        const target = document.getElementById(`talk-message-${reply.target.turn}-${reply.target.message}`);
        if (target) {
          target.scrollIntoView({ block: "center", behavior: "smooth" });
          target.classList.add("reply-highlight");
          setTimeout(() => target.classList.remove("reply-highlight"), 1800);
        }
      } }));
  }

  const at = when(turn.at);
  setText(r.at, at.text);
  setAttr(r.at, "datetime", turn.at || null);
  setAttr(r.at, "title", at.title);
}

/* Full size, in the same dialog shell `openPanel` uses for a question's
   panel - a plain same-origin `<img>` here rather than a sandboxed iframe,
   since `web::attachment_response` already serves this from a closed
   content-type whitelist with `nosniff` and there is no agent-authored
   markup to contain. */
function showAttachment(url, name) {
  const dialog = $("attachment-view");
  const img = $("attachment-view-img");
  setText($("attachment-view-h"), name || "Attachment");
  img.src = url;
  img.alt = name || "";
  if (!dialog.open) dialog.showModal();
}

function closeAttachmentView() {
  const dialog = $("attachment-view");
  if (dialog.open) dialog.close();
}

/* Shared by the talk composer's own attachment queue below - one counter is
   enough since only one composer is ever active at a time. */
let nextLocalAttachmentId = 1;

/* Scroll the page so the last turn's top sits just below the sticky header.
   The header (.top) uses position:sticky;top:0, so scrollIntoView would hide
   the first line behind it. We account for its height with scroll-margin-top
   set via JS on the target element, using getBoundingClientRect for a
   reliable measurement regardless of safe-area insets or zoom level.
   `containerId` is always "talk-turns", the standing chat's transcript. */
function scrollToLastTurn(containerId, { smooth = false, target = null } = {}) {
  const turns = $(containerId);
  if (!turns.children.length) return;
  const last = target || turns.lastElementChild;
  const header = document.querySelector(".top");
  const gap = header ? Math.ceil(header.getBoundingClientRect().height) + 4 : 0;
  last.style.scrollMarginTop = `${gap}px`;
  const motion = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  const pane = $("main").dataset.split === "1" ? $("view-talk") : null;
  const distance = Math.abs(last.getBoundingClientRect().top - (pane ? pane.getBoundingClientRect().top : 0) - gap);
  const nearby = distance <= (pane ? pane.clientHeight : window.innerHeight) * 1.5;
  last.scrollIntoView({ behavior: smooth && !motion && nearby ? "smooth" : "instant", block: "start" });
}

/* One pending placement for the visible conversation. Initial positioning is
   immediate after route/layout updates. Briefly correct actual layout shifts
   (for example an image loading), yielding as soon as the operator intervenes. */
let cancelTalkPosition = () => {};
let openingTalkPosition = false;
// Retain the target after placement so refreshes cannot turn it into a tail
// follow. Only user input, sending, or navigation releases that reading position.
let talkSearchFocus = null;
function chatTextKey(body) {
  let hash = 2166136261, length = 0;
  for (const c of body) { hash = Math.imul(hash ^ c.codePointAt(0), 16777619); length++; }
  return `${(hash >>> 0).toString(16).padStart(8, "0")}:${length}`;
}
function resolveTalkSearchTarget(focus) {
  const matches = [];
  talkTurns(state.talkDetail.talk).forEach((turn, i) => {
    const messages = turn.messages?.length ? turn.messages : [turn];
    messages.forEach((message, j) => {
      if (turn.at === focus.target.at && chatTextKey(message.body || "") === focus.target.text)
        matches.push({ turn: i, message: j });
    });
  });
  const exact = matches.find(m => m.turn === focus.target.turn && m.message === focus.target.message);
  const match = exact || (matches.length === 1 ? matches[0] : null);
  return match ? document.getElementById(`talk-message-${match.turn}-${match.message}`) : null;
}
function scheduleTalkPosition(initial) {
  if (state.route.inquiry) return;
  if (!initial && openingTalkPosition) return;
  cancelTalkPosition();
  const focus = talkSearchFocus;
  if (focus?.released) return;
  const target = focus ? resolveTalkSearchTarget(focus) : null;
  if (focus && !target) {
    if (!state.talkDetail.coreLoaded) return;
    talkSearchFocus = null;
    talkError("The matching message is no longer available. Showing the latest messages.");
  }
  openingTalkPosition = initial;
  const id = state.talkDetail.id;
  const pane = $("main").dataset.split === "1" ? $("view-talk") : null;
  const position = () => pane ? pane.scrollTop : window.scrollY;
  // Search placement owns layout corrections until user input. Native scroll
  // anchoring can otherwise move the opener behind the sticky header first.
  const scrollHost = pane || document.body;
  const overflowAnchor = scrollHost.style.overflowAnchor;
  if (target) scrollHost.style.overflowAnchor = "none";
  const current = () => state.route.name === "talk" && !state.route.inquiry && state.route.id === id && state.talkDetail.id === id && talkSearchFocus === (target ? focus : null);
  let frame = 0, timer = 0, observer = null, mutations = null, expected = null, anchorTop = null;
  const events = ["wheel", "touchstart", "pointerdown", "keydown"];
  const release = () => { if (focus) focus.released = true; stop(); };
  const stop = () => {
    cancelAnimationFrame(frame);
    clearTimeout(timer);
    observer?.disconnect();
    mutations?.disconnect();
    if (target) scrollHost.style.overflowAnchor = overflowAnchor;
    for (const event of events) window.removeEventListener(event, release, true);
    window.removeEventListener("scroll", onScroll, true);
    openingTalkPosition = false;
    if (cancelTalkPosition === stop) cancelTalkPosition = () => {};
  };
  const onScroll = () => {
    // Layout and browser scroll anchoring can also change the scroll offset.
    // Search placement yields to the input listeners above, not those shifts.
    if (!target && expected !== null && Math.abs(position() - expected) > 1) release();
  };
  cancelTalkPosition = stop;
  for (const event of events) window.addEventListener(event, release, { capture: true, passive: true });
  window.addEventListener("scroll", onScroll, true);
  frame = requestAnimationFrame(() => {
    if (!current()) { stop(); return; }
    openingTalkPosition = false;
    scrollToLastTurn("talk-turns", { smooth: !initial && !target, target });
    if (target) {
      focus.placed = true;
      target.classList.add("reply-highlight");
      setTimeout(() => target.classList.remove("reply-highlight"), 1800);
    }
    if (!initial) { stop(); return; }
    const last = target || $("talk-turns").lastElementChild;
    if (!last) { stop(); return; }
    const header = document.querySelector(".top");
    // Split panes already start below the header and disable scroll margins in
    // CSS. Match scrollIntoView's pane edge rather than adding the header twice.
    const anchorPosition = () => last.getBoundingClientRect().top
      - (pane ? pane.getBoundingClientRect().top
        : header ? Math.ceil(header.getBoundingClientRect().height) + 4 : 0);
    expected = position();
    // The sticky header may resize during the initial scroll itself. Search
    // targets must correct to the requested header gap, not preserve that drift.
    anchorTop = target ? 0 : anchorPosition();
    const correct = () => {
      if (!current() || (!target && Math.abs(position() - expected) > 1) || !last.isConnected || (!target && last !== $("talk-turns").lastElementChild)) { stop(); return; }
      if (Math.abs(anchorPosition() - anchorTop) > 1) {
        scrollToLastTurn("talk-turns", { target });
        expected = position();
        if (!target) anchorTop = anchorPosition();
      }
    };
    observer = new ResizeObserver(correct);
    observer.observe($("talk-turns"));
    if (target) {
      // Sections can insert siblings after placement. In split view the parent
      // has a fixed height, so watch its child list as well as element sizes.
      // Elements earlier in the document (daemon banner, ask bar, alerts) can
      // also resize, so watch every earlier sibling of each ancestor up to body.
      const watched = new Set();
      const observeSiblings = () => {
        for (let node = $("talk-turns"); node && node !== document.body; node = node.parentElement) {
          for (let sibling = node.previousElementSibling; sibling; sibling = sibling.previousElementSibling)
            observer.observe(sibling);
          const parent = node.parentElement;
          if (parent && !watched.has(parent)) {
            watched.add(parent);
            observer.observe(parent);
            mutations.observe(parent, { childList: true });
          }
        }
      };
      mutations = new MutationObserver(() => { observeSiblings(); correct(); });
      observeSiblings();
    }
    if (header) observer.observe(header);
    if (!target) timer = setTimeout(stop, 2000);
  });
}

/* ---- standing chat ------------------------------------------------------ *
 * A conversation that stays open, for questions, investigation and thinking
 * out loud between tasks. Opening one takes no agent turn, because there is
 * nothing yet to answer (see `talk::begin`'s doc); a turn here can run for
 * `talk::TURN_TIMEOUT`, since the agent is expected to run commands and read
 * their output rather than answer from what it already knows.
 */
const talkTurns = (talk) => (talk && Array.isArray(talk.turns) ? talk.turns : []);
const talkTurnsMd = (talk) => (talk && Array.isArray(talk.turn_bodies_md) ? talk.turn_bodies_md : []);

/* What names a conversation before it has a title of its own: the first
   thing the operator said, if anything has been said yet. */
function talkOpener(talk) {
  if (talk && talk.title && talk.title.text) return talk.title.text;
  const first = talkTurns(talk).find((turn) => turn.who === "operator");
  return first ? String(first.body || "") : "";
}

/* ---- unread -------------------------------------------------------------- *
 * `state.talkReads` holds one timestamp per conversation: the `at` of the
 * newest agent turn the operator has actually had on screen. An agent turn
 * newer than that is unread; a conversation never opened has no entry, so
 * every agent turn in it counts. The operator's own turns are never
 * "unread" - they wrote them. */
function talkUnreadTurns(talk) {
  const lastRead = Date.parse((talk && state.talkReads[talk.id]) || "") || 0;
  return talkTurns(talk).filter((turn) =>
    turn.who === "agent" && (Date.parse(turn.at) || 0) > lastRead);
}

function talkUnreadCount(talk) {
  if (!talk) return 0;
  const turns = talkTurns(talk);
  const last = turns.length && turns[turns.length - 1].at;
  if (last && (Date.parse(state.talkReads[talk.id]) || 0) >= Date.parse(last)) return 0;
  return Number.isInteger(talk.unread_count) ? talk.unread_count : talkUnreadTurns(talk).length;
}

/* Called only once a conversation's real turns are on screen - never from
   the list, which shows a preview and must not itself clear anything. */
function markTalkRead(talk) {
  const turns = talkTurns(talk);
  const at = turns.length ? turns[turns.length - 1].at : new Date().toISOString();
  if (state.talkReads[talk.id] === at) return;
  state.talkReads[talk.id] = at;
  saveCollapsed(TALK_READS_KEY, state.talkReads);
  renderTalks();
}

/* Marks every conversation currently in `state.talks` read as of the last
   turn already on screen - never `Date.now()`, or a reply that lands after
   this runs would be swallowed as already-read. One combined save and
   re-render, not one per talk, so this stays a single write regardless of
   how many conversations there are. */
async function markAllTalksRead() {
  // The explicit action walks older summaries too, without downloading turns.
  try { while (talksNext) await loadOlderTalks(); } catch (error) {
    failFor(false, `Could not mark conversations read: ${error.message}`, error);
    return;
  }
  const talks = state.talks;
  if (!talks) return;
  let changed = false;
  for (const talk of talks) {
    const turns = talkTurns(talk);
    /* No turn on screen yet, unlike `markTalkRead` which is only called once
       the operator actually has the conversation open: here nothing has been
       viewed, so there is no "now" to anchor a read marker to, and no unread
       agent turn to clear either - skip it rather than risk swallowing the
       conversation's first real reply. */
    if (!turns.length) continue;
    const at = turns[turns.length - 1].at;
    if (state.talkReads[talk.id] === at) continue;
    state.talkReads[talk.id] = at;
    changed = true;
  }
  if (!changed) return;
  saveCollapsed(TALK_READS_KEY, state.talkReads);
  renderTalks();
  announce("All conversations marked as read.");
}

/* Open first, then newest first - the same ordering `Talks::list` uses on
   the server: what the operator is still using belongs above what they are
   done with. Sorting on `updated_at` instead would lift a conversation to
   the top on every agent reply, rearranging the list under the operator's
   finger - so position is identity, and a closed conversation does not jump
   to the top of the list the moment it is closed. */
function sortTalks(list) {
  return list.slice().sort((a, b) => {
    const rank = (a.status === "open" ? 0 : 1) - (b.status === "open" ? 0 : 1);
    const started = (talk) => Date.parse(talk.created_at) || 0;
    return rank || started(b) - started(a);
  });
}

/* The context meter's words, from the server's `context` object - the
   percentage is computed there against the conversation's current model, so
   nothing here divides anything. Unknown tokens say "unknown" rather than a
   number; an unknown window shows the count alone. After a model/agent switch
   the figure still describes the old session until the next turn re-measures. */
function formatTokens(n) {
  if (n >= 1e6) return `${(n / 1e6).toFixed(1).replace(/\.0$/, "")}M`;
  if (n >= 1e3) return `${Math.round(n / 1e3)}k`;
  return String(n);
}

function talkContextLabel(ctx) {
  if (!ctx || typeof ctx.tokens !== "number") return null;
  const approx = ctx.estimated ? "~" : "";
  let text = typeof ctx.window === "number" && typeof ctx.percent === "number"
    ? `${approx}${formatTokens(ctx.tokens)} / ${formatTokens(ctx.window)} (${ctx.percent}%)`
    : `${approx}${formatTokens(ctx.tokens)} tokens`;
  if (ctx.since_switch) text += " · re-measured next turn";
  return { text, warn: Boolean(ctx.warn), estimated: Boolean(ctx.estimated) };
}

/* One tooltip for the card and the detail tag, so they cannot disagree. */
function contextTitle(label) {
  const parts = [];
  if (label && label.warn) parts.push("This conversation is getting long; consider starting a new one.");
  if (label && label.estimated) {
    parts.push("Estimated from the transcript at ~3.5 chars/token; ignores tool output and the CLI's own system prompt.");
  }
  if (!parts.length) parts.push("Input tokens the agent reported for its last reply, against the model's context window.");
  return parts.join(" ");
}

function contextTag(ctx) {
  const label = talkContextLabel(ctx);
  const tag = el("span", { class: "tag", "data-tone": label && label.warn ? "rust" : "ink" });
  setText(tag, label ? `context ${label.text}` : "context unknown");
  setAttr(tag, "title", contextTitle(label));
  return tag;
}

function createTalkCard() {
  const chipSlot = el("span", { class: "talk-chip" });
  const thinking = el("span", { class: "tag talk-thinking", "data-tone": "blue", text: "thinking…" });
  const whenSlot = el("time", { class: "card-when" });
  const unread = el("span", { class: "badge talk-unread" });
  const title = el("h2", { class: "card-title" });
  const agent = el("span", { class: "repo" });
  const turns = el("span");
  const tasks = el("span", { class: "win" });
  const context = el("span", { class: "win" });
  const meta = el("div", { class: "card-meta" }, agent, turns, tasks, context);
  const last = el("p", { class: "card-event" });
  const snippet = el("p", { class: "card-snippet" });
  const stateIcon = el("span", { class: "talk-state-icon", "aria-hidden": "true" });
  const stateLabel = el("span", { class: "talk-state-label" });
  const stateReason = el("span", { class: "talk-state-reason" });
  const state = el("p", { class: "talk-state" }, stateIcon, stateLabel, stateReason);
  /* A sibling of the card, never inside it: links do not nest. */
  const stateLink = el("a", { class: "talk-state-link" });

  const card = el("a", { class: "card" },
    el("div", { class: "card-top" }, chipSlot, thinking, whenSlot, unread),
    title, meta, state, last, snippet,
  );
  const row = el("li", {}, card, stateLink);
  row.refs = { card, chipSlot, thinking, whenSlot, unread, title, agent, turns, tasks, context, last, snippet, state, stateIcon, stateLabel, stateReason, stateLink };
  return row;
}

/* Server-derived triage state. Words and a glyph carry the meaning; colour only
   reinforces it. Unknown is a state of its own, never rendered as idle. */
const TALK_STATE = {
  needs_owner: { label: "Needs owner", icon: "!", tone: "rust" },
  needs_attention: { label: "Needs attention", icon: "▲", tone: "rust" },
  unknown: { label: "Unknown", icon: "?", tone: "gold" },
  working: { label: "Working", icon: "●", tone: "blue" },
  waiting: { label: "Waiting", icon: "◔", tone: "teal" },
  closed: { label: "Closed", icon: "■", tone: "ink" },
  completed: { label: "Completed", icon: "✓", tone: "teal" },
  idle: { label: "Idle", icon: "–", tone: "ink" },
};
function talkState(talk) {
  const st = talk.chat_status;
  const known = st && TALK_STATE[st.kind];
  return known ? { ...st, ...known } : { kind: "unknown", ...TALK_STATE.unknown, reason: "status unavailable", owner_count: 0 };
}
function talkStateHref(link) {
  if (!link || typeof link.id !== "string" || !link.id) return null;
  const id = encodeURIComponent(link.id);
  if (link.kind === "decision") return `#/decisions`;
  if (link.kind === "task") return `#/tasks/${id}`;
  if (link.kind === "run") return `#/runs/${id}`;
  return null;
}
function renderTalkState(r, talk) {
  const st = talkState(talk);
  const count = st.kind === "needs_owner" && st.owner_count > 1 ? ` (${st.owner_count})` : "";
  setAttr(r.state, "data-state", st.kind);
  setAttr(r.state, "data-tone", st.tone);
  setText(r.stateIcon, st.icon);
  setText(r.stateLabel, `${st.label}${count}`);
  setText(r.stateReason, st.reason || "");
  show(r.stateReason, Boolean(st.reason));
  setAttr(r.state, "aria-label", `${st.label}${count}${st.reason ? `: ${st.reason}` : ""}`);
  const href = (st.kind === "needs_owner" || st.kind === "needs_attention") ? talkStateHref(st.link) : null;
  show(r.stateLink, Boolean(href));
  if (href) {
    setAttr(r.stateLink, "href", href);
    setText(r.stateLink, st.link.kind === "decision" ? "Open pending decisions" : `Open ${st.link.kind}`);
  }
  setAttr(r.row, "data-talk-state", st.kind);
}

function updateTalkCard(row, talk) {
  const r = row.refs;
  r.row = row;
  const status = String(talk.status || "open");
  const turns = talkTurns(talk);
  const tone = toneOf(status, TALK_STATUS);

  const hit = searchHit("chats", talk.id);
  const target = hit?.target;
  const suffix = target ? `/message/${target.turn}/${target.message}?${new URLSearchParams({ at: target.at, text: target.text })}` : "";
  r.card.setAttribute("href", `#/chat/${talk.id}${suffix}`);
  r.card.onclick = event => {
    if (event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    if (target && location.hash === r.card.getAttribute("href")) {
      event.preventDefault();
      cancelTalkPosition();
      talkSearchFocus = { target, placed: false, released: false };
      renderTalk();
    }
  };
  setAttr(r.card, "data-talk-id", talk.id);
  setAttr(r.card, "data-tone", tone);
  setAttr(row, "data-tone", tone);

  setChip(r.chipSlot, status, TALK_STATUS);
  show(r.thinking, talkIsThinking(talk));

  /* LINE-style at-a-glance: a numbered badge plus a bolder title, both gone
     the moment the conversation has no unseen agent turns left. */
  const unread = talkUnreadCount(talk);
  setText(r.unread, unread > 99 ? "99+" : String(unread));
  setAttr(r.unread, "aria-label", unread > 0 ? `${unread} unread` : null);
  show(r.unread, unread > 0);
  setAttr(r.card, "data-unread", unread > 0 ? "1" : null);

  const at = when(talk.updated_at || talk.created_at);
  setText(r.whenSlot, at.text);
  setAttr(r.whenSlot, "datetime", talk.updated_at || talk.created_at);
  setAttr(r.whenSlot, "title", `updated ${at.title}`);

  setText(r.title, firstLine(talkOpener(talk)) || `conversation ${shortId(talk.id)}`);
  setText(r.agent, talk.agent || "");
  show(r.agent, Boolean(talk.agent));
  const ctxLabel = talkContextLabel(talk.context);
  setText(r.context, ctxLabel ? `context ${ctxLabel.text}` : "context unknown");
  setAttr(r.context, "data-warn", ctxLabel && ctxLabel.warn ? "1" : null);
  setAttr(r.context, "title", contextTitle(ctxLabel));
  setText(r.turns, plural(talk.turn_count ?? turns.length, "turn", "turns"));
  const tasks = Array.isArray(talk.tasks) ? talk.tasks.length : 0;
  setText(r.tasks, tasks ? plural(tasks, "task filed", "tasks filed") : "");
  show(r.tasks, tasks > 0);
  separate(r.turns.parentNode);

  const tail = turns.length ? turns[turns.length - 1] : null;
  setText(r.last, tail && tail.who === "agent" ? firstLine(tail.body) : "");
  show(r.last, Boolean(tail && tail.who === "agent"));
  renderSnippet(r.snippet, searchHit("chats", talk.id));
  renderTalkState(r, talk);
}

function renderTalks() {
  const list = $("talks-list");
  const talks = state.talks;
  renderTalkIndicators();
  const unreadOnly = Boolean(state.talksUnreadOnly);
  const ownerOnly = Boolean(state.talksOwnerOnly);
  const ownerToggle = $("talks-owner-only");
  if (ownerToggle && typeof ownerToggle.setAttribute === "function") {
    ownerToggle.setAttribute("aria-pressed", String(ownerOnly));
    const owing = (talks || []).filter((t) => talkState(t).kind === "needs_owner").length;
    setText($("talks-owner-count"), owing ? String(owing) : "");
    show($("talks-owner-count"), owing > 0);
  }
  const unreadToggle = $("talks-unread-only");
  if (unreadToggle && typeof unreadToggle.setAttribute === "function") {
    unreadToggle.setAttribute("aria-pressed", String(unreadOnly));
  }
  $("talks-mark-all-read").disabled = !talks || talks.length === 0;

  if (talks === null) {
    setText($("talks-count"), "Loading…");
    show($("talks-empty"), false);
    show($("talks-unread-empty"), false);
    return;
  }

  const hasOlder = typeof talksNext === "string" && talksNext !== "";
  const ownerTalks = ownerOnly ? talks.filter((t) => talkState(t).kind === "needs_owner") : talks;
  const unreadTalks = unreadOnly ? ownerTalks.filter((t) => talkUnreadCount(t) > 0) : ownerTalks;
  show($("talks-empty"), talks.length === 0);
  /* The box only makes sense once there is a conversation to search. While
     searching, the list is the server's hits within the loaded conversations. */
  show($("talks-search"), talks.length > 0);
  show($("talks-search-clear"), state.talksSearch !== "");
  const searching = talks.length > 0 && searchText("chats") !== "";
  const searchMatched = searching
    ? unreadTalks.filter((t) => state.search.chats.hits.has(t.id))
    : unreadTalks;
  const kind = searching
    ? renderSearchStatus("chats", $("talks-search-status"), "conversations", searchMatched.length)
    : (show($("talks-search-status"), false), "idle");
  const visible = kind === "error" ? [] : searchMatched;

  const open = talks.filter((t) => t.status === "open").length;
  const countText = talks.length === 0
    ? "No conversations yet"
    : unreadOnly
      ? `${plural(visible.length, "unread conversation", "unread conversations")}${hasOlder ? ", older not loaded" : ""}`
      : open ? `${plural(open, "conversation open", "conversations open")}` : "nothing open";
  setText($("talks-count"), countText);

  const unreadEmpty = talks.length > 0 && (unreadOnly || ownerOnly) && visible.length === 0
    && (!searching || (kind === "ok" && state.search.chats.total > 0));
  if (unreadEmpty) {
    setText(
      $("talks-unread-empty-text"),
      ownerOnly && hasOlder ? "Searching older conversations for owner decisions…" :
      ownerOnly && !unreadOnly ? "No conversations need your decision." : searching
        ? "No unread conversations match this search."
        : hasOlder
          ? "No unread conversations among loaded conversations. Older conversations are not loaded yet."
          : "No unread conversations.",
    );
  }
  show($("talks-unread-empty"), unreadEmpty);

  syncList(list, sortTalks(visible), (t) => t.id, createTalkCard, updateTalkCard);
  markSelected();
}

/* The rail and dock carry the total unread agent turns across every
   conversation - not whether one is thinking, which is what the "thinking…"
   tag on each card is for. The accessible name says what the bare numeral
   means. */
function renderTalkIndicators() {
  const count = (state.talks || []).reduce((sum, talk) => sum + talkUnreadCount(talk), 0);
  for (const id of ["talk-badge-rail", "talk-badge-dock"]) {
    const badge = $(id);
    setText(badge, count > 99 ? "99+" : String(count));
    show(badge, count > 0);
  }
  for (const link of document.querySelectorAll('[data-nav="talks"]')) {
    setAttr(link, "aria-label", count > 0 ? `Chat, ${count} unread` : "Chat");
  }
  return count;
}

/* A wait is newer than an overlapping list read. Keep its activity visible
   until a read that observed that same wait proves the server released it. */
function talkIsThinking(talk) {
  return Boolean(talk && (talk.thinking || state.talkWaits.has(talk.id)));
}

let talksNext = null;
function reconcileTalkStatus(talk) {
  const saved = state.talkStatusUpdates?.get(talk.id);
  if (!saved) return talk;
  if (Date.parse(talk.updated_at) > Date.parse(saved.updated_at)) {
    state.talkStatusUpdates.delete(talk.id);
    return talk;
  }
  return { ...talk, status: saved.status };
}
let olderTalksFlight = null;
let olderTalksRead = null;
function talkReadOptions(rows) {
  const reads = Object.fromEntries(rows.filter(row => state.talkReads[row.id]).map(row => [row.id, state.talkReads[row.id]]));
  return { headers: { "x-talk-reads": JSON.stringify(reads) } };
}
async function getTalkRows(url) {
  const data = await getJson(url);
  const rows = Array.isArray(data) ? data : data.rows;
  const readRows = rows.filter(row => state.talkReads[row.id]);
  if (readRows.length) {
    const byId = new Map();
    for (let i = 0; i < readRows.length; i += 50) {
      const batch = readRows.slice(i, i + 50);
      const counted = await getJson(`${API.talks}?ids=${encodeURIComponent(batch.map(row => row.id).join(","))}`, talkReadOptions(batch));
      for (const row of counted) byId.set(row.id, row);
    }
    for (let i = 0; i < rows.length; i++) if (byId.has(rows[i].id)) rows[i] = byId.get(rows[i].id);
  }
  return data;
}
function showOlderTalks() {
  const message = !talksNext ? ""
    : state.talksOwnerOnly
      ? "Older conversations are not loaded yet and may include owner-waiting goals."
      : state.talksUnreadOnly
        ? "Older conversations are not loaded yet and may include unread messages."
        : "Older conversations are available.";
  sectionNotice("talks-h", "talks-load-state", message);
  const box = $("talks-load-state");
  if (box) for (const button of box.querySelectorAll("button")) button.remove();
  if (talksNext && box) box.append(el("button", { type: "button", class: "btn btn-quiet", text: "Load older conversations", onclick: () => loadOlderTalks().catch(error => {
    sectionNotice("talks-h", "talks-load-state", error.message, () => loadOlderTalks());
  }) }));
}
function loadOlderTalks() {
  if (olderTalksFlight) return olderTalksFlight;
  const refresh = storeReads.get("talks");
  if (refresh) return refresh.promise.then(() => loadOlderTalks());
  if (!talksNext) return Promise.resolve();
  const cursor = talksNext;
  const read = { changed: new Set(), superseded: false };
  olderTalksRead = read;
  olderTalksFlight = (async () => {
    let page;
    try {
      page = await getTalkRows(`${API.talks}/page?before=${encodeURIComponent(cursor)}`);
    } catch (error) {
      if (error.status !== 409) throw error;
      // Membership snapshots expire. Resume from a new snapshot, skipping
      // pages already on screen, rather than trapping the button in retries.
      const known = new Set((state.talks || []).map(row => row.id));
      let next = null;
      const recovered = new Map();
      do {
        page = await getTalkRows(`${API.talks}/page${next ? `?before=${encodeURIComponent(next)}` : ""}`);
        for (const row of page.rows) recovered.set(row.id, row);
        next = page.next;
        // Replayed open rows do not count as progress through closed history.
      } while (next && !page.rows.some(row => row.status !== "open" && !known.has(row.id)));
      // Rows retained from the expired snapshot may have been closed,
      // removed or corrupted while outside the new first history page.
      const retained = [...known].filter(id => !recovered.has(id));
      for (let i = 0; i < retained.length; i += 50) {
        const batch = await getTalkRows(`${API.talks}?ids=${encodeURIComponent(retained.slice(i, i + 50).join(","))}`);
        for (const row of batch) recovered.set(row.id, row);
      }
      page = { rows: [...recovered.values()], next, revalidated: retained };
    }
    // A refresh may have replaced this membership snapshot while we waited.
    if (talksNext !== cursor || read.superseded) return;
    // Deltas may finish while this page is in flight. Preserve both their
    // updated rows and their deletions, including IDs not previously loaded.
    const rows = page.rows.filter(row => !read.changed.has(row.id));
    state.talks = mergeStore("talks", rows.map(reconcileTalkStatus), {
      changed: (page.revalidated || []).filter(id => !read.changed.has(id)), removed: [],
    });
    talksNext = page.next;
    renderTalks();
    showOlderTalks();
  })().finally(() => { olderTalksFlight = null; olderTalksRead = null; });
  return olderTalksFlight;
}

function loadTalks(change) {
  return loadStore("talks", API.talks, change, (list, partial, observed, fetched, delta) => {
    if (olderTalksRead) {
      if (delta) {
        for (const id of [...delta.changed, ...delta.removed]) olderTalksRead.changed.add(id);
      } else olderTalksRead.superseded = true;
    }
    state.talkListGeneration = (state.talkListGeneration || 0) + 1;
    state.talks = list.map(reconcileTalkStatus);
    for (const talk of fetched) trackTalkThinking(talk, observed.get(talk.id));
    renderStoreList(partial, renderTalks);
    refreshSearch("chats");
  });
}

/* Refresh one conversation. This must not decide which conversation is on
   screen - that is the router's job, in `applyRoute` - and the wait strip is
   settled from here whether or not the reply landed while the operator was
   looking at something else. */
/* Roster and personas are per repository and cheap to remember, so opening a
   conversation can draw its selectors (disabled) before the detail arrives.
   An empty answer is still an answer: it replaces what was cached. */
const talkChoices = new Map();
let lastPersonas = [];

function rememberTalkChoices(repo, roster, personas) {
  if (personas.length > 0) lastPersonas = personas;
  if (repo) talkChoices.set(repo, { roster, personas });
}

/* A detail shell for a conversation whose full record is still in flight. */
function talkShell(id, summary) {
  const known = summary && talkChoices.get(summary.repo);
  return {
    id,
    talk: null,
    summary: summary || null,
    roster: known ? known.roster : [],
    personas: known ? known.personas : lastPersonas,
  };
}

// A section owns its request until navigation or completion. Repeated refresh
// signals join pending work instead of continually superseding slow responses.
const detailSections = new Map();
let detailSectionGeneration = 0;
function cancelDetailSections(prefix = "") {
  detailSectionGeneration++;
  for (const [key, job] of detailSections) {
    if (!key.startsWith(prefix)) continue;
    job.controller.abort();
    detailSections.delete(key);
  }
}
function sectionRequest(key, url, accept, reject, text = false, refresh = false) {
  if (detailSections.has(key)) {
    const pending = detailSections.get(key);
    if (refresh) pending.refresh = () => sectionRequest(key, url, accept, reject, text);
    return pending.promise;
  }
  const controller = new AbortController();
  const job = { controller };
  detailSections.set(key, job);
  job.promise = (text ? getText : getJson)(url, { signal: controller.signal })
    .then(value => { if (detailSections.get(key) === job) return accept(value); })
    .catch(error => { if (detailSections.get(key) === job && error.name !== "AbortError") return reject(error); })
    .finally(() => {
      if (detailSections.get(key) !== job) return;
      detailSections.delete(key);
      if (job.refresh) return job.refresh();
    });
  return job.promise;
}
const sectionNoticePending = new WeakMap();
function sectionNotice(anchorId, key, message, retry, { pending = false, snapshot = false } = {}) {
  const anchor = $(anchorId);
  if (!anchor) return;
  let active = sectionNoticePending.get(anchor);
  if (!active) sectionNoticePending.set(anchor, active = new Set());
  if (pending) active.add(key);
  else active.delete(key);
  if (active.size) anchor.setAttribute("aria-busy", "true");
  else anchor.removeAttribute("aria-busy");
  // Keep both the snapshot and any error/Retry in place until this read settles.
  if (pending && snapshot) return;
  let box = $(key);
  if (!box) {
    box = el("div", { id: key, role: "status", class: "view-sub" });
    anchor.after(box);
  }
  const signature = `${message}:${Boolean(retry)}`;
  if (box.dataset.signature === signature) return;
  box.dataset.signature = signature;
  clear(box);
  if (message) box.append(el("span", { text: message }));
  if (retry) box.append(el("button", { type: "button", class: "btn btn-quiet", text: "Retry", onclick: retry }));
  show(box, Boolean(message));
}

// A frame callback runs before paint; the following task lets that paint finish.
// Joined core reads also share that barrier so an immediate sections response
// cannot finish before a second caller resumes and dispatches duplicate work.
const talkCorePaints = new WeakMap();
function afterTalkPaint() {
  return new Promise(resolve => {
    const doc = typeof document === "undefined" ? null : document;
    let done = false, frame, timeout;
    const finish = () => {
      if (done) return;
      done = true;
      doc?.removeEventListener("visibilitychange", hidden);
      if (typeof cancelAnimationFrame !== "undefined") cancelAnimationFrame(frame);
      if (typeof clearTimeout !== "undefined") clearTimeout(timeout);
      resolve();
    };
    const hidden = () => { if (doc.hidden) finish(); };
    if (doc?.hidden) return setTimeout(finish, 0);
    doc?.addEventListener("visibilitychange", hidden);
    // A suspended frame must not hold conversationPriority (and every health
    // read waiting behind it) forever, even if visibility has not changed.
    timeout = setTimeout(finish, 250);
    frame = requestAnimationFrame(() => setTimeout(finish, 0));
  });
}

/* Operation responses omit detail-only fields. Keep the last known task
   snapshot until a fresh detail arrives, and supersede older reads. */
function acceptTalkUpdate(talk) {
  if (state.talkDetail.id !== talk.id) return;
  cancelDetailSections();
  state.talkDetail.talk = { ...state.talkDetail.talk, pending_messages: [], ...talk };
  loadTalk(talk.id, { background: true });
}

function applyTalkSections(detail) {
  if (!detail.talk || !detail.sections) return;
  const { context, context_for, persona_name, persona_avatar, operator_name,
    goal_link, goal_link_for, ...metadata } = detail.sections;
  Object.assign(detail.talk, metadata);
  if (context_for === detail.talk.updated_at) Object.assign(detail.talk, { context, persona_name, persona_avatar, operator_name });
  if (goal_link_for === detail.talk.updated_at) Object.assign(detail.talk, { goal_link, goal_link_for });
}

async function loadTalk(id, { background = false, recoverVersion = true } = {}) {
  const release = typeof conversationPriority === "undefined" ? () => {} : conversationPriority.begin();
  const generation = detailSectionGeneration;
  const detail = state.talkDetail;
  const wait = state.talkWaits.get(id);
  const observed = wait && { generation: wait.generation, startedAt: Date.now() };
  const current = () => detailSectionGeneration === generation && state.talkDetail === detail && state.talkDetail.id === id;
  const retry = () => loadTalk(id, { background: true });
  let loaded;
  try {
    sectionNotice("talk-meta", "talk-core-state", "Loading conversation…", null, { pending: true, snapshot: Boolean(detail.talk) });
    const core = sectionRequest(`talk:${id}:core`, `${API.talk(id)}/core`, talk => {
      trackTalkThinking(talk, observed);
      if (!current()) return;
      detail.coreLoaded = true;
      // The server omits an empty queue, so a merged snapshot would keep the
      // last non-empty one after the session took it.
      detail.talk = { ...detail.talk, pending_messages: [], ...talk };
      applyTalkSections(detail);
      sectionNotice("talk-meta", "talk-core-state", "");
      renderTalk();
      ok();
    }, error => {
      if (error.status === 404) endTalkTurn(id);
      if (!current()) return;
      detail.coreLoaded = false;
      if (error.status === 404) {
        detail.talk = null;
        detail.gone = true;
        renderTalk();
        ok();
        return;
      }
      sectionNotice("talk-meta", "talk-core-state", `Conversation: ${error.message}`, retry);
      failFor(background, `Could not load conversation ${shortId(id)}: ${error.message}`, error);
    }, false, background);
    await core;
    // Coalesced reads wait for trailing refreshes but keep the first promise's
    // value. Use the status recorded by the latest core callback instead.
    loaded = detail.coreLoaded;
    if (loaded && current()) {
      if (!talkCorePaints.has(core)) talkCorePaints.set(core, afterTalkPaint());
      await talkCorePaints.get(core);
    }
  } finally { release(); }
  if (!loaded || !current()) return;
  const version = detail.talk.updated_at;
  const currentSections = () => current() && detail.talk?.updated_at === version;
  sectionNotice("talk-task-progress", "talk-sections-state", "Loading related tasks and choices…", null, { pending: true, snapshot: Boolean(detail.sections) });
  await sectionRequest(`talk:${id}:sections:${version}`, `${API.talk(id)}/sections`, data => {
    if (!currentSections()) return;
    detail.sections = data;
    detail.sectionsError = false;
    detail.roster = data.roster;
    detail.personas = data.personas;
    if (detail.talk) {
      applyTalkSections(detail);
      rememberTalkChoices(detail.talk.repo, data.roster, data.personas);
    }
    sectionNotice("talk-task-progress", "talk-sections-state", "");
    renderTalkSections();
  }, error => {
    if (currentSections()) {
      detail.sectionsError = true;
      sectionNotice("talk-task-progress", "talk-sections-state", `Related information: ${error.message}`, retry);
      renderTalkSections();
    }
  }, false, background);
  // The server can save between reads, including during a trailing refresh.
  // Inspect the latest applied snapshot, not the first callback's result.
  const sectionsVersion = detail.sections?.goal_link_for;
  if (recoverVersion && currentSections() && !detail.sectionsError
      && sectionsVersion != null && sectionsVersion !== version) {
    await loadTalk(id, { background, recoverVersion: false });
  }
}

/* The server uses Done alone as completion, for the same tasks as the list. */
function talkTasksSummary(progress) {
  return ["running", "held", "blocked", "failed", "parked", "queued", "done"]
    .filter((status) => progress.counts[status] > 0)
    .map((status) => `${progress.counts[status]} ${status}`).join(" · ");
}

const TALK_TASKS_STORAGE_KEY = "magi.talkTasksOpen";

function renderTalkGoal(talk) {
  const goals = Array.isArray(talk && talk.goals) ? talk.goals : [];
  let goal = goals.find(goal => goal.id === talk.selected_goal) || goals.at(-1);
  const context = talk?.display_context;
  // A newer owner topic can supersede a finished goal for display only.
  // Automatic notices must never displace an active authorization.
  const isOwner = turn => turn.messages?.length
    ? turn.messages.some(message => turnWho({ ...turn, ...message }) === "operator")
    : turnWho(turn) === "operator";
  const ownerIndex = (talk?.turns || []).findLastIndex(isOwner);
  // A completed goal is superseded only by owner input after it completed; a
  // progress question asked while it ran must not hide its Completed state.
  // Goals without a completion time fall back to the originating turn.
  const completedAt = Date.parse(goal?.last_checked || "");
  const ownerAt = Date.parse(talk?.turns?.[ownerIndex]?.at || "");
  const movedOn = Number.isFinite(completedAt) && Number.isFinite(ownerAt)
    ? ownerAt > completedAt
    : Number.isInteger(goal?.source_turn) && ownerIndex > goal.source_turn;
  if (goal && context?.purpose && goal.state === "completed" && movedOn) goal = null;
  const link = $("talk-goal-open");
  const details = $("talk-summary-details");
  if (details.dataset.talkId !== String(talk?.id || "")) {
    details.dataset.talkId = String(talk?.id || "");
    details.open = false;
  }
  show($("talk-goal"), Boolean(talk));
  show(link, false);
  setAttr(link, "href", null);
  const purpose = goal ? `Goal: ${goal.purpose}` : context?.purpose || (
    context?.state === "empty" ? "No conversation topic yet." : "Conversation context unavailable.");
  setText($("talk-goal-purpose"), purpose);
  setText($("talk-summary-purpose"), purpose);
  const runnableLabel = talk?.thinking && goal?.started != null && goal.started === goal.wake
    ? "Working" : "Ready to continue";
  const labels = { runnable: runnableLabel, waiting: "Waiting", owner: "Needs your input",
    completed: "Completed", paused: "Paused", stopped: "Stopped" };
  const contextLabels = { current: "Discussion", recent: "Discussion · Recent topic",
    unavailable: "Discussion · Context unavailable", empty: "Discussion · No topic yet" };
  setText($("talk-goal-state"), goal ? labels[goal.state] || goal.state
    : contextLabels[context?.state] || "Discussion · Context unavailable");
  const repo = goal ? goal.repo ?? talk.repo : null;
  const repoName = typeof repo === "string" ? repo.split(/[\\/]/).filter(Boolean).slice(-2).join("/") : "";
  setAttr($("talk-goal-step"), "title", repoName ? repo : null);
  const step = repoName ? [`Repo: ${repoName}`] : [];
  if (goal?.step) step.push(`Step: ${goal.step}`);
  if (goal && ["runnable", "waiting"].includes(goal.state)) {
    const checked = Date.parse(goal.last_checked || "");
    if (!Number.isFinite(checked)) step.push("Evidence not checked yet");
    else if (Date.now() - checked > 5 * 60 * 1000) step.push("Evidence may be stale");
    try {
      const facts = JSON.parse(goal.evidence || "{}");
      if (["tasks", "runs", "prs", "watches"].some(key => Array.isArray(facts[key])
          && facts[key].some(item => item.evidence?.unavailable || item.observation?.unavailable))
          || facts.decisions?.unavailable) step.push("Evidence unavailable");
    } catch { step.push("Evidence unavailable"); }
  }
  setText($("talk-goal-freshness"), step.filter(text => text.startsWith("Evidence")).join(" · "));
  setText($("talk-goal-step"), step.filter(text => !text.startsWith("Evidence")).join(" · "));
  setText($("talk-summary-step"), step.join(" · "));
  show($("talk-goal-step"), Boolean(repoName || goal?.step));
  if (!goal) return;
  const target = talk.goal_link;
  // References arrive separately from the transcript. Never retain a link
  // from an older selected goal or a stale enrichment response.
  if (!target || target.goal !== goal.id || talk.goal_link_for !== talk.updated_at
      || !["run", "task"].includes(target.kind) || typeof target.id !== "string"
      || !target.id || target.id === "." || target.id === ".." || /[/\\]/.test(target.id)) {
    step.push((goal.tasks?.length || goal.runs?.length) ? "Run details unavailable" : "No run yet");
    setText($("talk-goal-step"), step.filter(text => !text.startsWith("Evidence")).join(" · "));
    setText($("talk-summary-step"), step.join(" · "));
    show($("talk-goal-step"), true);
    return;
  }
  setAttr(link, "href", `#/${target.kind === "run" ? "runs" : "tasks"}/${encodeURIComponent(target.id)}`);
  setText(link, `${target.kind === "run" ? "Run" : "Task"} ${shortId(target.id)}`);
  show(link, true);
}

function renderTalkTasks(talk) {
  renderTalkGoal(talk);
  const panel = $("talk-tasks-panel");
  const progress = talk && talk.task_progress;
  const tasks = Array.isArray(talk && talk.tasks) ? talk.tasks : [];
  const status = $("talk-task-progress");
  const text = $("talk-task-progress-text");
  const link = $("talk-task-progress-open");
  show(status, true);
  show(link, Boolean(progress && progress.state === "incomplete"));
  show($("talk-task-progress-note"), Boolean(progress && progress.state === "complete"));
  if (!progress) {
    setText(text, "Linked tasks: not loaded yet.");
  } else if (progress.state === "none") {
    setText(text, "No linked tasks.");
  } else if (progress.state === "complete") {
    setText(text, `Linked tasks: all ${progress.total} complete.`);
  } else {
    setText(text, "Linked tasks: ");
    setText(link, `${progress.total - progress.done} of ${progress.total} unfinished`);
    link.onclick = () => {
      panel.open = true;
      const first = $("talk-tasks").querySelector("a");
      if (first) {
        first.scrollIntoView({ block: "center" });
        first.focus({ preventScroll: true });
      }
    };
  }
  show(panel, Boolean(progress && tasks.length));
  if (!progress || tasks.length === 0) return;
  setText($("talk-tasks-count"), talkTasksSummary(progress));
  const unfinished = new Set(progress.unfinished_ids);
  const ordered = [...tasks].sort((a, b) => Number(unfinished.has(b.id)) - Number(unfinished.has(a.id)));
  syncList($("talk-tasks"), ordered, (t) => t.id, createTalkTaskRow, updateTalkTaskRow);

  /* Folded is the default for any conversation the operator hasn't touched
     this panel on before; once they open or close it here, that sticks by
     talk id so returning to the same standing Chat keeps their choice, but
     switching to a different one never inherits it. */
  const talkId = String(talk.id || "");
  if (panel.dataset.talkId !== talkId) {
    panel.dataset.talkId = talkId;
    panel.open = isSectionOpen(loadCollapsed(TALK_TASKS_STORAGE_KEY), talkId, false);
  }
}

function createTalkTaskRow() {
  const chipSlot = el("span");
  const title = el("span");
  const link = el("a", { class: "talk-task-link" }, chipSlot, title);
  const row = el("li", {}, link);
  row.refs = { link, chipSlot, title };
  return row;
}

function updateTalkTaskRow(row, task) {
  const r = row.refs;
  const status = String(task.status_str || task.status || "");
  setChip(r.chipSlot, status, TASK_STATUS);
  setText(r.title, `${task.title || task.id} · ${shortId(task.id)}`);
  /* Every row opens the task detail page, whether or not a run exists yet:
     it reaches all of the task's attempts and runs, and its target does not
     change as the task progresses. task.id is immutable, so writing the href
     on every update is harmless. */
  setAttr(r.link, "href", `#/tasks/${encodeURIComponent(task.id)}`);
}

function renderTalkReply() {
  const box = $("talk-reply-preview");
  const reply = state.talkReply;
  clear(box);
  show(box, Boolean(reply && reply.id === state.talkDetail.id));
  if (!reply || reply.id !== state.talkDetail.id) return;
  append(box, [el("span", { text: `Reply to ${reply.who}: ${reply.excerpt}` }),
    el("button", { class: "btn btn-quiet", type: "button", text: "Cancel reply",
      onclick: () => { state.talkReply = null; renderTalkReply(); } })]);
}

function talkCloseReason(talk) {
  if (state.talkStatusRequests.has(talk.id)) return state.talkStatusRequests.get(talk.id) === "close"
    ? "Closing this conversation…" : "Reopening this conversation…";
  if (state.talkSubmissions.has(talk.id)) return "Wait for the message to be accepted before closing.";
  if ($("f-talk-say").value.trim() || (state.talkAttachments.id === talk.id && state.talkAttachments.items.length))
    return "Send or remove your unsent message and attachments before closing.";
  if (talk.pending || talk.pending_messages?.length || talk.pending_attachments?.length)
    return "Send or clear the queued input before closing.";
  return "";
}

function renderTalkStatusButton(action, busy, disabled) {
  const button = $(`talk-${action}-go`);
  button.disabled = disabled;
  setAttr(button, "aria-busy", busy ? "true" : "false");
  setText(button, action === "close"
    ? (busy ? "Closing…" : "Close this conversation")
    : (busy ? "Reopening…" : "Reopen this conversation"));
}

function renderTalkClose(talk = state.talkDetail.talk) {
  if (!talk) return;
  const action = state.talkStatusRequests.get(talk.id);
  const reason = talk.status === "open" || action ? talkCloseReason(talk) : "";
  renderTalkStatusButton("close", action === "close", Boolean(reason));
  renderTalkStatusButton("reopen", action === "reopen", Boolean(action));
  $("f-talk-say").disabled = Boolean(action);
  $("talk-file-input").disabled = Boolean(action);
  $("talk-send").disabled = Boolean(action) || talkAttachmentsBusy();
  setText($("talk-close-reason"), reason);
  show($("talk-close-reason"), Boolean(reason));
}

function renderTalk() {
  if (state.talkReply && state.talkReply.id !== state.talkDetail.id) state.talkReply = null;
  renderTalkReply();
  const talk = state.talkDetail.talk;
  const wait = talk ? state.talkWaits.get(talk.id) : undefined;
  const busy = Boolean(wait) || Boolean(talk && talk.thinking);

  if (!talk) {
    const gone = Boolean(state.talkDetail.gone);
    const summary = gone ? null : state.talkDetail.summary;
    const title = summary && summary.title ? summary.title : "Loading conversation…";
    setText($("talk-h"), gone ? "This conversation no longer exists." : title);
    const repoName = summary && typeof summary.repo === "string" ? summary.repo.split(/[\\/]/).filter(Boolean).pop() : "";
    const meta = summary ? `${shortId(state.talkDetail.id)}${repoName ? ` · ${repoName}` : ""}` : "";
    setText(
      $("talk-meta"),
      gone ? `${shortId(state.talkDetail.id)} · It was deleted. Pick another conversation from the list.` : meta,
    );
    const head = $("talk-status");
    clear(head);
    if (summary && summary.status) {
      head.append(chip(summary.status, TALK_STATUS));
    }
    clear($("talk-turns"));
    show($("talk-tasks-panel"), false);
    renderTalkGoal(null);
    show($("talk-task-progress"), !gone);
    setText($("talk-task-progress-text"), "Linked tasks: not loaded yet.");
    show($("talk-task-progress-open"), false);
    show($("talk-task-progress-note"), false);
    show($("talk-say"), false);
    show($("talk-composer"), !gone);
    show($("talk-closed"), false);
    show($("talk-close-go"), false);
    show($("talk-reopen-go"), false);
    show($("talk-close-reason"), false);
    show($("talk-wait"), false);
    if (!gone) {
      /* Nothing cached and no list row (a direct link): a disabled
         placeholder keeps the selectors in place until the detail lands. */
      const shown = summary || { agent: "Loading…", persona: "default", status: "open" };
      renderTalkAgent(shown, true, true);
      renderTalkPersona(shown, true, true);
      show($("talk-implementers-box"), true);
      renderTalkImplementers(shown, true, true);
    } else {
      show($("talk-agent-box"), false);
      show($("talk-persona-box"), false);
      show($("talk-implementers-box"), false);
    }
    clear($("talk-delete-box"));
    renderTalkThumbs();
    return;
  }

  /* The conversation's real turns are on screen from here on - this is the
     one place that counts as "the operator saw it". But a hidden document is
     not a screen: the change stream keeps this render current even while the
     tab is backgrounded or the phone is asleep, and that refresh must not
     silently clear an unread the operator never looked at. The
     visibilitychange handler below re-renders once the tab is actually
     looked at again, which is what marks it read. */
  afterTalkPaint().then(() => {
    if (!document.hidden && state.talkDetail.talk === talk && state.route.name === "talk") markTalkRead(talk);
  });

  const status = String(talk.status || "open");
  /* The operator's own message, shown immediately and held until the
     transcript on disk has grown past it - the ten-second re-read below
     replaces the whole conversation and would otherwise make the message
     the operator just sent vanish for the rest of the wait. */
  const pending = wait && wait.pending && talkTurns(talk).length <= wait.since
    ? [{ who: "operator", body: wait.pending.body, at: wait.pending.at }]
    : [];
  const turns = [...talkTurns(talk), ...pending];

  const head = $("talk-status");
  clear(head);
  head.append(chip(status, TALK_STATUS));
  head.append(contextTag(talk.context));

  setText($("talk-h"), firstLine(talkOpener(talk)) || `Conversation ${shortId(talk.id)}`);
  const started = when(talk.created_at);
  setText($("talk-meta"),
    `${shortId(talk.id)} · ${talk.agent || "agent"} · ${plural(turns.length, "turn", "turns")} · started ${started.text}`);
  setAttr($("talk-meta"), "title", `${talk.id}\nstarted ${started.title}`);

  const turnsMd = talkTurnsMd(talk);
  const previousTail = $("talk-turns").lastElementChild;
  const viewportBottom = $("main").dataset.split === "1"
    ? $("view-talk").getBoundingClientRect().bottom : window.innerHeight;
  const followingTail = !previousTail || previousTail.getBoundingClientRect().bottom <= viewportBottom + 80;
  syncList(
    $("talk-turns"),
    turns.flatMap((turn, i) => {
      const messages = turn.messages && turn.messages.length ? turn.messages : [turn];
      return messages.map((message, j) => ({ turn: { ...turn, ...message }, md: turnsMd[i], noticeMd: talk.turn_messages_md?.[i]?.[j], key: `${i}-${j}`, conversationId: talk.id,
        replyTarget: i < talkTurns(talk).length ? { turn: i, message: j } : null,
        operatorName: talk.operator_name, operatorAvatar: talk.operator_avatar,
        magiAvatar: talk.magi_avatar, personaName: talk.persona_name, personaAvatar: talk.persona_avatar }));
    }),
    (item) => item.key, createTurnRow, updateTurnRow,
  );

  /* Auto-scroll: the one-second tickTalkWaits tick makes this stricter than a
     one-shot render would need - turnCount must actually hold still across a
     render that changes nothing else, or the page would yank every second. */
  const turnCount = turns.length;
  const lastIsPending = wait && wait.pending
    && turns.length > 0 && turns[turns.length - 1].who === "operator"
    && turns[turns.length - 1].body === wait.pending.body;
  if (talkSearchFocus?.released && followingTail) talkSearchFocus = null;
  if (talkSearchFocus) {
    state.openingTalk = false;
    if (!talkSearchFocus.placed && !talkSearchFocus.released && state.talkDetail.coreLoaded) scheduleTalkPosition(true);
  } else if (state.openingTalk) {
    state.openingTalk = false;
    if (turnCount > 0) scheduleTalkPosition(true);
  } else if (followingTail && turnCount > state.prevTalkTurnCount && !lastIsPending) {
    scheduleTalkPosition(false);
  }
  state.prevTalkTurnCount = turnCount;

  let approvals = $("talk-merge-approvals");
  if (!approvals) {
    approvals = el("div", { id: "talk-merge-approvals" });
    $("talk-turns").after(approvals);
  }
  clear(approvals);
  for (const approval of talk.merge_approvals || []) {
    const row = el("div", { class: "talk-pending" },
      el("p", { text: `Merge decision: ${approval.target.pr} at ${approval.target.head}` }));
    row.append(el("p", { text: "You can also ask in this chat to repair findings, dismiss an obsolete approval, withdraw the PR, or replace its implementation. The agent checks which recovery operations are available and asks for any required confirmation." }));
    for (const choice of ["merge", "hold"]) {
      row.append(el("button", { class: "btn", type: "button", text: choice === "merge" ? "Merge this head" : "Hold", onclick: async (event) => {
        event.currentTarget.disabled = true;
        try {
          await postJson(API.answer(approval.question), { choice, talk: talk.id, head: approval.target.head });
          await loadTalk(talk.id);
        } catch (error) {
          row.append(el("p", { text: error.message }));
        }
      } }));
    }
    approvals.append(row);
  }

  renderTalkTasks(talk);

  const canSay = status === "open";
  show($("talk-say"), canSay);
  show($("talk-composer"), true);
  show($("talk-closed"), !canSay);
  show($("talk-close-go"), canSay);
  show($("talk-reopen-go"), !canSay);
  renderTalkClose(talk);
  renderTalkThumbs();
  const uploading = talkAttachmentsBusy();
  $("f-talk-say").disabled = state.talkStatusRequests.has(talk.id);
  $("talk-send").disabled = uploading || state.talkStatusRequests.has(talk.id);
  // A message sent while an omp turn runs is steered into it.
  setText($("talk-send"), uploading ? "Uploading…" : busy ? "Steer" : "Send");
  renderTalkPending(talk);
  renderTalkAgent(talk, busy);
  renderTalkPersona(talk, busy);
  renderTalkImplementers(talk, busy);
  show($("talk-wait"), busy);
  if (!busy) show($("talk-live"), false);
  renderTalkDelete(talk);
}

function renderTalkSections() {
  const talk = state.talkDetail.talk;
  if (!talk) return;
  const busy = state.talkWaits.has(talk.id) || Boolean(talk.thinking);
  renderTalkTasks(talk);
  renderTalkAgent(talk, busy);
  renderTalkPersona(talk, busy);
  renderTalkImplementers(talk, busy);
  // Configuration supplies display names and avatars too. Patch those labels
  // without rebuilding prose, reply controls, or the operator's selection.
  const identity = { operatorName: talk.operator_name, operatorAvatar: talk.operator_avatar,
    magiAvatar: talk.magi_avatar, personaName: talk.persona_name, personaAvatar: talk.persona_avatar };
  for (const row of $("talk-turns").children) updateTurnIdentity(row, row.dataset.who, identity);
  const head = $("talk-status");
  clear(head);
  head.append(chip(String(talk.status || "open"), TALK_STATUS), contextTag(talk.context));
}

/* The agent selector. Native <select>, so a phone gets its own picker. Never
   touched while it has focus (a refresh must not yank an open picker), and
   disabled whenever a switch could not be honoured: a turn in flight, a
   switch already posting, a closed conversation, or nobody to switch to. */
let talkAgentSwitching = false;

function renderTalkAgent(talk, busy, loading = false) {
  const box = $("talk-agent-box");
  const select = $("talk-agent");
  loading = loading || !state.talkDetail.sections || state.talkDetail.sectionsError;
  const roster = state.talkDetail.roster || [];
  show(box, loading || roster.length > 0);
  if (document.activeElement !== select) {
    clear(select);
    const ids = roster.map((r) => r.id);
    const entries = ids.includes(talk.agent) ? roster : [{ id: talk.agent, kind: "", runnable: false }, ...roster];
    for (const r of entries) {
      select.append(el("option", {
        value: r.id,
        text: r.kind ? `${r.id} (${r.kind})` : r.id,
        disabled: !(r.runnable || r.id === talk.agent),
      }));
    }
    select.value = talk.agent;
  }
  select.disabled = loading || busy || talkAgentSwitching || talkPersonaSwitching || talkImplementersSwitching
    || String(talk.status || "open") !== "open" || roster.length < 2;
}

/* ---- Chat defaults: the last Agent / Persona / Implementers the operator
   picked, applied to the next new conversation only. One key, written only
   after a manual switch succeeded (never from render/load, which would
   overwrite it with an old conversation's values). Per browser: the server
   check in `talk::begin_with` is what keeps a stale value harmless. ------- */
const TALK_DEFAULTS_KEY = "magi-talk-defaults";
let talkDefaultsMemory = {};

function readTalkDefaults() {
  let stored = {};
  try {
    const parsed = JSON.parse(localStorage.getItem(TALK_DEFAULTS_KEY) || "{}");
    if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) stored = parsed;
  } catch (_) { /* denied or junk: fall back to the in-memory copy */ }
  const out = { ...talkDefaultsMemory, ...stored };
  if (typeof out.agent !== "string") delete out.agent;
  if (typeof out.persona !== "string") delete out.persona;
  if (!Number.isInteger(out.implementers)) delete out.implementers;
  return out;
}

function rememberTalkDefault(field, value) {
  talkDefaultsMemory = { ...readTalkDefaults(), [field]: value };
  try { localStorage.setItem(TALK_DEFAULTS_KEY, JSON.stringify(talkDefaultsMemory)); } catch (_) { /* private mode */ }
}

function newTalkBody() {
  const d = readTalkDefaults();
  const body = {};
  if (d.agent) body.preferred_agent = d.agent;
  if (d.persona !== undefined) body.persona = d.persona;
  if (d.implementers !== undefined) body.implementers = d.implementers;
  return body;
}

async function switchTalkAgent() {
  const id = state.talkDetail.id;
  const select = $("talk-agent");
  const agent = select.value;
  const current = state.talkDetail.talk;
  if (!id || !current || agent === current.agent) return;
  talkAgentSwitching = true;
  renderTalk();
  try {
    const talk = await postJson(API.talkAgent(id), { agent });
    rememberTalkDefault("agent", talk.agent);
    /* Only the conversation still on screen takes the answer: the operator
       may have navigated away while this was in flight. */
    if (state.talkDetail.id === id) {
      acceptTalkUpdate(talk);
      announce(`Agent changed to ${agent}.`);
    }
    loadTalks().catch(() => {});
    ok();
  } catch (error) {
    fail(`Could not change the agent: ${error.message}`);
  } finally {
    talkAgentSwitching = false;
    if (state.talkDetail.id === id) {
      select.blur();
      renderTalk();
    }
  }
}

/* The persona selector: a tone for this conversation, independent of the
   agent. Same rules as the agent selector - left alone while focused, and
   disabled during a turn, while either change is posting, or once closed. The
   built-in list always arrives, so it does not depend on the roster. */
let talkPersonaSwitching = false;
const talkPersonaAvatar = avatarImg("talk-persona-avatar");
$("talk-persona-box").querySelector(".talk-agent-label").prepend(talkPersonaAvatar);

function renderTalkPersona(talk, busy, loading = false) {
  const box = $("talk-persona-box");
  const select = $("talk-persona");
  loading = loading || !state.talkDetail.sections || state.talkDetail.sectionsError;
  const personas = state.talkDetail.personas || [];
  show(box, loading || personas.length > 0);
  const current = talk.persona || "default";
  const entry = personas.find((p) => p.id === current);
  setAvatar(talkPersonaAvatar, talk.persona_avatar || (entry && entry.avatar) || "");
  if (document.activeElement !== select) {
    clear(select);
    const ids = personas.map((p) => p.id);
    const entries = ids.includes(current) ? personas : [{ id: current, name: current }, ...personas];
    for (const p of entries) select.append(el("option", { value: p.id, text: p.name }));
    select.value = current;
  }
  select.disabled = loading || busy || talkPersonaSwitching || talkAgentSwitching || talkImplementersSwitching
    || String(talk.status || "open") !== "open";
}

/* How many implementers the tasks this conversation files use. Same rules as
   the persona selector; the server validates and the choice is put back on a
   refusal. */
let talkImplementersSwitching = false;

function renderTalkImplementers(talk, busy, loading = false) {
  const select = $("talk-implementers");
  // List summaries may omit the count. Leave it blank until core arrives,
  // rather than showing the previous conversation's choice or guessing Solo.
  if (document.activeElement !== select) select.value = String(talk.implementers || (loading ? "" : 1));
  select.disabled = loading || busy || talkImplementersSwitching || talkPersonaSwitching
    || talkAgentSwitching || String(talk.status || "open") !== "open";
}

async function switchTalkImplementers() {
  const id = state.talkDetail.id;
  const select = $("talk-implementers");
  const implementers = Number(select.value);
  const current = state.talkDetail.talk;
  if (!id || !current || implementers === (current.implementers || 1)) return;
  talkImplementersSwitching = true;
  renderTalk();
  try {
    const talk = await postJson(API.talkImplementers(id), { implementers });
    rememberTalkDefault("implementers", talk.implementers || 1);
    if (state.talkDetail.id === id) {
      acceptTalkUpdate(talk);
      announce(`Implementers set to ${implementers === 1 ? "Solo" : implementers}.`);
    }
    loadTalks().catch(() => {});
    ok();
  } catch (error) {
    select.value = String(current.implementers || 1);
    fail(`Could not change the implementers: ${error.message}`);
  } finally {
    talkImplementersSwitching = false;
    if (state.talkDetail.id === id) {
      select.blur();
      renderTalk();
    }
  }
}

async function switchTalkPersona() {
  const id = state.talkDetail.id;
  const select = $("talk-persona");
  const persona = select.value;
  const current = state.talkDetail.talk;
  if (!id || !current || persona === (current.persona || "default")) return;
  talkPersonaSwitching = true;
  renderTalk();
  try {
    const talk = await postJson(API.talkPersona(id), { persona });
    rememberTalkDefault("persona", talk.persona || "default");
    if (state.talkDetail.id === id) {
      acceptTalkUpdate(talk);
      announce(`Persona changed to ${persona}.`);
    }
    loadTalks().catch(() => {});
    ok();
  } catch (error) {
    fail(`Could not change the persona: ${error.message}`);
  } finally {
    talkPersonaSwitching = false;
    if (state.talkDetail.id === id) {
      select.blur();
      renderTalk();
    }
  }
}

/* Pending is server data, not an optimistic browser-only message: it survives
   reload and shows an attachment count so an image can never disappear from
   the operator's understanding of what will be sent next. */
function renderTalkPending(talk) {
  const box = $("talk-pending");
  const text = String(talk.pending || "");
  const attachments = Array.isArray(talk.pending_attachments) ? talk.pending_attachments : [];
  const busy = Boolean(talk.thinking) || state.talkWaits.has(talk.id);
  clear(box);
  show(box, Boolean(text || attachments.length));
  if (!text && attachments.length === 0) return;
  append(box, [
    el("p", { class: "panel-note", text: "Queued for the next reply" }),
    text && !(talk.pending_messages || []).length ? el("pre", { class: "talk-pending-text", text }) : null,
    attachments.length ? el("p", { class: "frame-note", text: `${plural(attachments.length, "attachment", "attachments")} queued` }) : null,
    !busy ? el("button", { class: "btn", type: "button", text: "Resume queued draft", onclick: resumeTalkPending }) : null,
    el("button", { class: "btn btn-quiet", type: "button", text: "Clear", onclick: clearTalkPending }),
    !(talk.pending_messages && talk.pending_messages.length) ? el("button", { class: "btn btn-quiet", type: "button", text: "Edit text", onclick: editTalkPending }) : null,
  ]);
  (talk.pending_messages || []).forEach((message, index) => {
    const avatar = avatarImg("turn-avatar");
    setAvatar(avatar, message.sender === "external" ? "" : message.sender === "magi" ? (talk.magi_avatar || magiIconState.avatar) : talk.operator_avatar);
    box.append(el("div", { class: `queued-message${message.sender === "magi" ? " magi-pending" : ""}` }, avatar,
      message.reply ? el("p", { class: "reply-quote", text: `Reply to ${message.reply.sender === "external" ? "External" : message.reply.sender === "magi" ? "MAGI" : message.reply.who}: ${message.reply.excerpt}` }) : null,
      el("strong", { text: message.sender === "external" ? "External" : message.sender === "magi" ? "MAGI" : (talk.operator_name || "YOU") }),
      message.display ? renderNoticeDisplay(message.display, talk.pending_messages_md?.[index])
        : message.sender === "magi" && Array.isArray(talk.pending_messages_md?.[index])
          ? mdBlock("notification-prose", talk.pending_messages_md[index]) : el("p", { class: "turn-text", text: message.body || `${message.attachments.length} attachment(s)` }),
      message.sender !== "magi" ? el("button", { class: "btn btn-quiet", type: "button", text: "Edit text", onclick: () => editTalkPending(index) }) : null));
  });
}

async function resumeTalkPending() {
  const id = state.talkDetail.id;
  const talk = state.talkDetail.talk;
  if (!id || !talk) return;
  try {
    const next = await postJson(API.talkPendingResume(id), {});
    if (state.talkDetail.id === id) {
      acceptTalkUpdate(next);
      trackTalkThinking(next);
      renderTalk();
    }
    announce("Queued draft resumed.");
    loadTalks();
  } catch (error) {
    if (error.status === 409) await loadTalk(id);
    talkError(`Could not resume the queued draft: ${error.message}`);
  }
}

async function editTalkPending(messageIndex) {
  if (!Number.isInteger(messageIndex)) messageIndex = null;
  const id = state.talkDetail.id;
  const talk = state.talkDetail.talk;
  if (!id || !talk) return;
  const expectedText = String(talk.pending || "");
  const expectedAttachments = Array.isArray(talk.pending_attachments)
    ? talk.pending_attachments.map((attachment) => attachment.id)
    : [];
  const currentText = messageIndex === null ? expectedText : talk.pending_messages[messageIndex].body;
  const text = window.prompt("Edit queued text", currentText);
  if (text === null || text === currentText) return;
  try {
    const next = await postJson(API.talkPendingEdit(id), { text, message: messageIndex, expected_text: expectedText, expected_attachments: expectedAttachments });
    if (state.talkDetail.id === id) {
      acceptTalkUpdate(next);
      trackTalkThinking(next);
      renderTalk();
    }
    announce("Queued text updated. Attachments are preserved.");
    loadTalks();
  } catch (error) {
    if (error.status === 409) await loadTalk(id);
    talkError(`Could not edit the queued message: ${error.message}`);
  }
}

async function clearTalkPending() {
  const id = state.talkDetail.id;
  const talk = state.talkDetail.talk;
  if (!id || !talk) return;
  const expectedText = String(talk.pending || "");
  const expectedAttachments = Array.isArray(talk.pending_attachments)
    ? talk.pending_attachments.map((attachment) => attachment.id)
    : [];
  try {
    const next = await postJson(API.talkPendingClear(id), { expected_text: expectedText, expected_attachments: expectedAttachments });
    if (state.talkDetail.id === id) {
      acceptTalkUpdate(next);
      renderTalk();
    }
    announce("Queued message cleared.");
    loadTalks();
  } catch (error) {
    if (error.status === 409) await loadTalk(id);
    talkError(`Could not clear the queued message: ${error.message}`);
  }
}

/* One timer services every busy conversation: it redraws the visible wait
   strip and refreshes all conversations every ten seconds as insurance when
   the change stream is unavailable. */
function tickTalkWaits() {
  const now = Date.now();
  for (const [id, wait] of state.talkWaits) {
    if (now - wait.lastPoll >= 10000) {
      wait.lastPoll = now;
      loadTalk(id, { background: true });
    }
  }

  const box = $("talk-wait");
  const wait = state.talkDetail.id ? state.talkWaits.get(state.talkDetail.id) : undefined;
  if (!wait) {
    show(box, false);
    show($("talk-live"), false);
    return;
  }
  const secs = Math.max(Math.round((now - wait.waitFrom) / 1000), 0);
  setText(box.querySelector(".waiting-text"), secs >= 90
    ? "Still working — a standing chat turn can run for several minutes while the agent investigates. Long, but not stuck."
    : "The agent is looking into it.");
  setText(box.querySelector(".waiting-secs"), `${secs}s`);
  show(box, true);
  pollTalkLive(state.talkDetail.id);
}

/* An omp turn streams: `GET /api/talks/{id}/live` holds the reply so far and
   the tool it is running. Polled once a second by the wait timer, one request
   at a time, with plain fetch so the global busy indicator stays quiet. */
let talkLiveInFlight = false;
async function pollTalkLive(id) {
  if (talkLiveInFlight) return;
  talkLiveInFlight = true;
  try {
    const res = await fetch(API.talkLive(id), { priority: "low" });
    if (state.talkDetail.id !== id || !state.talkWaits.has(id)) return;
    const live = res.status === 200 ? await res.json() : null;
    renderTalkLive(live);
  } catch {
    /* The next tick asks again; a missed snapshot only delays the stream. */
  } finally {
    talkLiveInFlight = false;
  }
}

function renderTalkLive(live) {
  const box = $("talk-live");
  const text = live?.text?.trim() || "";
  const activity = live?.stopping ? "Stopping…" : (live?.activity || "");
  setText(box.querySelector(".talk-live-activity"), activity);
  show(box.querySelector(".talk-live-activity"), Boolean(activity));
  setText(box.querySelector(".talk-live-text"), text);
  show(box.querySelector(".talk-live-text"), Boolean(text));
  show(box, Boolean(text || activity));
  // Only a working omp session can stop; an idle resident one just waits.
  show($("talk-stop"), Boolean(live?.busy) && !live.stopping);
}

async function stopTalkTurn() {
  const id = state.talkDetail.id;
  if (!id) return;
  try {
    await request(API.talkStop(id), { method: "POST" });
    announce("Asked the agent to stop.");
  } catch (error) {
    talkError(`Could not stop the agent: ${error.message}`);
  }
}

function beginTalkTurn(id, since, target, pending = null) {
  state.talkWaits.set(id, {
    since, target, pending, waitFrom: Date.now(), lastPoll: Date.now(),
    generation: nextTalkWaitGeneration++, confirmed: target === null, missingClaimSince: null,
  });
  if (!state.talkWaitTimer) state.talkWaitTimer = setInterval(tickTalkWaits, 1000);
  tickTalkWaits();
}

function endTalkTurn(id) {
  if (!state.talkWaits.has(id)) return;
  state.talkWaits.delete(id);
  if (state.talkDetail.id === id) {
    show($("talk-wait"), false);
    show($("talk-live"), false);
  }
  if (state.talkWaits.size === 0 && state.talkWaitTimer) {
    clearInterval(state.talkWaitTimer);
    state.talkWaitTimer = null;
  }
}

/* A TalkView can arrive from this browser, another device, or after reload.
   A known local target is settled by transcript growth, never merely by a
   claim disappearing: guard release and the reply write are distinct events.
   `observed` identifies the wait a GET saw when it began, so an older false
   response cannot release a later send. Once a matching response confirmed
   the claim, one matching false only schedules suspicion: a second false
   from a GET begun after that suspicion proves the process lost the claim,
   so a restart cannot leave the composer stale forever. */
function trackTalkThinking(talk, observed) {
  const wait = state.talkWaits.get(talk.id);
  if (wait) {
    if (wait.target !== null && (talk.turn_count ?? talkTurns(talk).length) >= wait.target) endTalkTurn(talk.id);
    else if (observed && observed.generation === wait.generation && talk.thinking) {
      wait.confirmed = true;
      wait.missingClaimSince = null;
    } else if (!talk.thinking && observed && observed.generation === wait.generation
      && wait.confirmed) {
      if (wait.missingClaimSince !== null && observed.startedAt > wait.missingClaimSince) {
        endTalkTurn(talk.id);
      } else {
        wait.missingClaimSince = Date.now();
      }
    }
    return;
  }
  if (talk.thinking) beginTalkTurn(talk.id, talk.turn_count ?? talkTurns(talk).length, null);
}

function talkError(message) {
  const box = $("talk-error");
  setText(box, message || "");
  show(box, Boolean(message));
}

/* ---- talk composer attachments ------------------------------------------ *
 * Three ways an image reaches the file input - the picker, a paste, or a
 * drop, all wired in wire() below to attachTalkFiles() - and one thing that
 * happens next: every file is POSTed the moment it arrives, well before Send
 * is even tappable, so the thumbnail row has something to key on and a slow
 * mobile upload is visible as progress rather than as a silent wait right
 * before the tap that would have started it. `say` later carries only the
 * ids this minted; see `API.talkAttachmentPost` and `web::validate_attachment`
 * for what the server actually accepts - this side repeats none of that
 * whitelist and just shows whatever message a rejection carries.
 */
function talkAttachmentsBusy() {
  return state.talkAttachments.id === state.talkDetail.id
    && state.talkAttachments.items.some((item) => item.status === "uploading");
}

function resetTalkAttachments(id) {
  for (const item of state.talkAttachments.items) {
    if (item.previewUrl) URL.revokeObjectURL(item.previewUrl);
  }
  state.talkAttachments = { id, items: [] };
}

/* A send owns the completed uploads present at its click. Removing just those
   objects synchronously means a later click or attachment cannot reuse them,
   and a delayed 202 cannot erase the later draft. */
function takeTalkAttachments(id) {
  if (state.talkAttachments.id !== id) return [];
  const taken = state.talkAttachments.items.filter((item) => item.status === "done");
  state.talkAttachments.items = state.talkAttachments.items.filter((item) => item.status !== "done");
  return taken;
}

function releaseTalkAttachments(items) {
  for (const item of items) {
    if (item.previewUrl) URL.revokeObjectURL(item.previewUrl);
  }
}

function restoreTalkSubmission(id, text, attachments) {
  if (state.talkAttachments.id === id) {
    const known = new Set(state.talkAttachments.items.map((item) => item.localId));
    state.talkAttachments.items.unshift(...attachments.filter((item) => !known.has(item.localId)));
  }
  if (state.talkDetail.id !== id) return;
  const box = $("f-talk-say");
  if (!box.value) box.value = text;
  else if (text && box.value !== text) box.value = `${text}\n\n${box.value}`;
  renderTalk();
}

function renderTalkThumbs() {
  const box = $("talk-say-thumbs");
  const items = state.talkAttachments.id === state.talkDetail.id ? state.talkAttachments.items : [];
  clear(box);
  show(box, items.length > 0);
  for (const item of items) {
    const thumb = el("div", { class: "say-thumb" });
    if (item.status === "uploading") thumb.classList.add("is-uploading");
    if (item.status === "error") thumb.classList.add("is-failed");
    thumb.append(el("img", { src: item.previewUrl || "", alt: "" }));
    if (item.status === "uploading") {
      thumb.append(el("div", { class: "say-thumb-spinner" }, el("i", {})));
    }
    thumb.append(el("button", {
      class: "say-thumb-remove", type: "button",
      "aria-label": `Remove ${item.name || "image"}`,
      onclick: () => removeTalkAttachment(item.localId),
    }, svg(
      "svg", { viewBox: "0 0 24 24", fill: "none", stroke: "currentColor", "stroke-width": "2.5", "stroke-linecap": "round" },
      svg("path", { d: "M6 6l12 12M18 6L6 18" }),
    )));
    box.append(thumb);
  }

  const uploading = items.filter((item) => item.status === "uploading").length;
  const status = $("talk-say-upload-status");
  setText(status, uploading > 0 ? `Uploading ${plural(uploading, "image", "images")}…` : "");
  show(status, uploading > 0);
}

function removeTalkAttachment(localId) {
  const items = state.talkAttachments.items;
  const at = items.findIndex((item) => item.localId === localId);
  if (at < 0) return;
  const [item] = items.splice(at, 1);
  if (item.previewUrl) URL.revokeObjectURL(item.previewUrl);
  renderTalk();
}

async function attachTalkFiles(files) {
  const id = state.talkDetail.id;
  if (!id || state.talkStatusRequests.has(id)) return;
  if (state.talkAttachments.id !== id) resetTalkAttachments(id);

  const images = [...files].filter((file) => file.type.startsWith("image/"));
  if (images.length === 0) return;

  for (const file of images) {
    // The operator can navigate to a different conversation between two
    // files of the same batch - every `await` below is a point where
    // `applyRoute` can swap `state.talkAttachments` out from under this loop.
    if (state.talkAttachments.id !== id) break;

    const localId = nextLocalAttachmentId++;
    const item = {
      localId,
      previewUrl: URL.createObjectURL(file),
      name: file.name || "image",
      status: "uploading",
      serverId: null,
    };
    state.talkAttachments.items.push(item);
    renderTalk();

    try {
      const att = await postBytes(API.talkAttachmentPost(id), file, file.name);
      item.status = "done";
      item.serverId = att.id;
    } catch (error) {
      // Kept, not dropped: "error" is what lets renderTalkThumbs show the
      // failed thumbnail instead of it vanishing without a trace.
      item.status = "error";
      if (state.talkAttachments.id === id) {
        talkError(`Could not attach ${item.name}: ${error.message}`);
      }
    }
    if (state.talkAttachments.id === id) renderTalk();
  }
}

/* Opening a talk takes no agent turn - see `talk::begin`'s doc - so this is
   as fast as any other write and needs no waiting state of its own. */
async function startTalk() {
  const go = $("talk-start-go");
  go.disabled = true;
  setText(go, "Opening…");
  try {
    const talk = await postJson(API.talks, newTalkBody());
    state.talks = sortTalks([talk, ...(state.talks || []).filter((t) => t.id !== talk.id)]);
    state.talkDetail = { ...talkShell(talk.id, talk), talk };
    trackTalkThinking(talk);
    renderTalks();
    announce("Conversation opened.");
    location.hash = `#/chat/${talk.id}`;
    // Apply navigation before starting requests: hashchange cancels old sections.
    applyRoute();
    loadTalk(talk.id, { background: true });
    ok();
  } catch (failure) {
    fail(`Could not open a conversation: ${failure.message}`);
  } finally {
    go.disabled = false;
    setText(go, "Start a conversation");
  }
}

async function sendTalkTurn(event) {
  event.preventDefault();
  const id = state.talkDetail.id;
  const box = $("f-talk-say");
  const text = box.value;
  if (!id || talkAttachmentsBusy() || state.talkStatusRequests.has(id)) return;
  const attachments = state.talkAttachments.id === id
    ? state.talkAttachments.items.filter((item) => item.status === "done")
    : [];
  if (!text.trim() && attachments.length === 0) {
    talkError("Say something, or attach an image, first.");
    box.focus();
    return;
  }

  talkError("");
  cancelTalkPosition();
  talkSearchFocus = null;
  const submissionReply = state.talkReply;
  state.talkReply = null;
  const submissionAttachments = takeTalkAttachments(id);
  const before = talkTurns(state.talkDetail.talk).length;
  const ownsTurn = !state.talkWaits.has(id) && !(state.talkDetail.talk && state.talkDetail.talk.thinking);
  if (ownsTurn) beginTalkTurn(id, before, before + 2, { body: text, at: new Date().toISOString() });
  state.talkSubmissions.set(id, (state.talkSubmissions.get(id) || 0) + 1);
  box.value = "";
  renderTalk();
  $("talk-wait").scrollIntoView({ block: "nearest" });

  try {
    /* 202, for exactly the reason `sendTurn` documents: a turn here can run
       for the whole of `talk::TURN_TIMEOUT`, and holding a connection open
       that long is not a thing to ask a phone to do. The reply arrives
       through the change stream's `talks_rev`, or the ten-second insurance
       in `tickTalkWait`. */
    const queued = await postJson(API.talkSay(id), {
      text,
      attachments: submissionAttachments.map((item) => item.serverId),
      reply_to: submissionReply ? submissionReply.target : null,
    });
    /* This 202 was received after the local wait was created, so it is the
       matching observation that makes a later fresh false useful for
       recovering from a process restart. */
    const wait = state.talkWaits.get(id);
    trackTalkThinking(queued, wait && { generation: wait.generation, startedAt: Date.now() });
    releaseTalkAttachments(submissionAttachments);
    if (state.talkDetail.id === id) {
      acceptTalkUpdate(queued);
      renderTalk();
      announce("Sent. The agent is answering.");
    }
    loadTalks();
    ok();
  } catch (error) {
    restoreTalkSubmission(id, text, submissionAttachments);
    if (state.talkDetail.id === id && !state.talkReply) state.talkReply = submissionReply;
    if (ownsTurn) endTalkTurn(id);
    talkError(`The message may not have been sent: ${error.message}`);
    if (state.talkDetail.id === id) await loadTalk(id);
  } finally {
    const remaining = state.talkSubmissions.get(id) - 1;
    if (remaining) state.talkSubmissions.set(id, remaining);
    else state.talkSubmissions.delete(id);
    if (state.talkDetail.id === id) renderTalkClose();
  }
}

async function changeTalkStatus(action) {
  const id = state.talkDetail.id;
  const current = state.talkDetail.talk;
  if (!id || !current || state.talkStatusRequests.has(id)) return;
  if (action === "close") {
    const reason = talkCloseReason(current);
    if (reason) { talkError(reason); return; }
  }
  state.talkStatusRequests.set(id, action);
  talkError("");
  renderTalkClose();
  const accept = talk => {
    state.talkStatusUpdates.set(id, { status: talk.status, updated_at: talk.updated_at });
    state.talks = (state.talks || []).map(row => row.id === id ? { ...row, status: talk.status, updated_at: talk.updated_at } : row);
    renderTalks();
    if (state.talkDetail.id === id) {
      acceptTalkUpdate(talk);
      renderTalk();
    }
  };
  try {
    const talk = await postJson(action === "close" ? API.talkClose(id) : API.talkReopen(id), {});
    accept(talk);
    announce(`Conversation ${action === "close" ? "closed" : "reopened"}.`);
    ok();
    // A list refresh is not part of the mutation's completion.
    loadTalks().catch(error => failFor(true, `Conversation list: ${error.message}`, error));
  } catch (error) {
    let confirmed;
    try {
      confirmed = await getJson(`${API.talk(id)}/core`);
      accept(confirmed);
    } catch (_) { /* A lost response cannot prove whether the write landed. */ }
    if (state.talkDetail.id === id) {
      const wanted = action === "close" ? "closed" : "open";
      talkError(confirmed?.status === wanted
        ? `Conversation ${action === "close" ? "closed" : "reopened"} (confirmed after a connection error).`
        : `${confirmed ? `Conversation is ${confirmed.status}.` : "Conversation status could not be confirmed; refresh before retrying."} ${error.message}`);
    }
  } finally {
    state.talkStatusRequests.delete(id);
    if (state.talkDetail.id === id) renderTalkClose();
  }
}

async function closeTalk() { return changeTalkStatus("close"); }
async function reopenTalk() { return changeTalkStatus("reopen"); }

/* Armed by the talk's own id, the same two-step confirm `renderRunDelete`
   uses: comparing against `talk.id` rather than a plain boolean means
   navigating to a different conversation resets the confirm state for free,
   with no separate "leaving this view" hook to remember to call. */
let armedTalkDelete = null;
let armedTalkDeleteFocused = null;

function renderTalkDelete(talk) {
  const box = $("talk-delete-box");
  if (!box) return;
  clear(box);

  const armed = armedTalkDelete === talk.id;
  if (!armed) armedTalkDeleteFocused = null;
  if (armed) {
    const cancel = el("button", {
      class: "btn btn-quiet",
      type: "button",
      text: "Cancel",
      onclick: () => {
        armedTalkDelete = null;
        renderTalkDelete(talk);
      },
    });
    const confirm = el("button", {
      class: "btn btn-quiet",
      type: "button",
      text: "Yes, delete conversation",
      onclick: () => deleteTalk(talk.id),
    });
    box.append(
      el("div", { class: "stakes-confirm" },
        el("p", { class: "stakes-warn", text: "Deleting removes the whole conversation and its artifacts. This cannot be undone." }),
        el("div", { class: "stakes-row" }, cancel, confirm),
      ),
    );
    if (armedTalkDeleteFocused !== talk.id) {
      armedTalkDeleteFocused = talk.id;
      requestAnimationFrame(() => cancel.focus({ preventScroll: true }));
    }
  } else {
    box.append(
      el("button", {
        class: "btn btn-quiet",
        type: "button",
        text: "Delete conversation…",
        onclick: () => {
          armedTalkDelete = talk.id;
          renderTalkDelete(talk);
        },
      }),
    );
  }
}

async function deleteTalk(id) {
  try {
    await deleteReq(API.talkDelete(id));
    ok();
    announce("Conversation deleted.");
    armedTalkDelete = null;
    await loadTalks();
    location.hash = "#/chat";
  } catch (error) {
    armedTalkDelete = null;
    fail(`Could not delete the conversation: ${error.message}`);
    renderTalk();
  }
}

/* ---- landing ----------------------------------------------------------- *
 * After a run wins, the land loop opens a pull request and watches it. The
 * only thing the operator needs from this panel is whether it is their turn,
 * so every state below ends in a sentence that says so in words. */

/* `pr` is frozen on RunSummary; the detail payload is whatever the server
   chose to include, so the run is asked first and the list second. */
function landOf(run) {
  if (run.pr && typeof run.pr === "object") return run.pr;
  const summary = (state.runs || []).find((r) => r.id === run.id);
  return summary && summary.pr && typeof summary.pr === "object" ? summary.pr : null;
}

/* Red checks are not a verdict on the run: the loop answers them with another
   fixer round, and only becomes the operator's problem once the round budget
   is spent. Saying which of those it is, in words, is the part that does not
   depend on colour or on a glyph. */
function landNote(pr) {
  if (pr.stale) {
    return "Last seen open. This run has finished, so that is not live state: " +
      "the pull request may have been merged or closed through another run.";
  }
  const rounds = Number(pr.rounds) || 0;
  const left = Math.max(rounds - (Number(pr.round) || 0), 0);
  if (pr.state === "merged") {
    const red = Array.isArray(pr.red_at_merge) ? pr.red_at_merge : [];
    return red.length
      ? `Merged with red checks (the forge did not require them): ${red.join(", ")}.`
      : "Merged. The land loop is finished with this run.";
  }
  if (pr.state === "closed") return "The pull request was closed without merging. This one needs you.";
  if (pr.checks === "red") {
    return left > 0
      ? `Checks failed, so a fixer round is coming \u2014 ${plural(left, "round", "rounds")} of ${rounds} left. Nothing is needed from you.`
      : `Checks failed and all ${rounds} fix rounds are spent. This one needs you.`;
  }
  if (pr.checks === "pending") return "Waiting on the checks. Nothing is needed from you.";
  if (pr.checks === "green") return "Checks are green; the loop is taking it to merge.";
  return "The check state could not be read from the forge.";
}

function checksChip(pr) {
  const level = String(pr.checks || "unknown");
  const check = CHECKS[level] || CHECKS.unknown;
  return el("span", {
    class: "checks",
    "data-checks": level,
    "data-glyph": check.glyph,
    text: check.word,
  });
}

/* ---- run detail -------------------------------------------------------- */
function viable(candidate) {
  /* Candidate::viable is a method, so it is not on the wire; the rule it
     encodes is. */
  return !candidate.failed && !candidate.empty;
}

/* The pointer from a run to its task's current attempt. The link shows as soon
   as a successor exists; only a resolved one reads as having finished the
   work (and mutes the chip, see `superseded`). An unresolved one is labelled
   with its state and never called the outcome. */
function successorNote(latest, inFlight) {
  if (!latest) return null;
  const link = el("a", { href: `#/runs/${latest.id}`, text: latest.short });
  if (latest.resolved && !inFlight) {
    return el("p", { class: "card-note card-superseded" },
      "Superseded by ", link,
      " — a later attempt at the same task finished this work.");
  }
  const state = latest.done === false
    ? "in flight"
    : `ended ${String(latest.status || "unknown").replace(/_/g, " ")} \u2014 not resolved`;
  return el("p", { class: "card-note" }, "Latest attempt: ", link, ` (${state})`);
}

/* ---- run detail: which record panels the operator opened --------------- *
 * One storage key, { runId: { panelKey: bool } }, newest 50 runs. The panels
 * are static elements updated in place, so a redraw never closes one; the
 * state is only restored when the displayed run changes. */
const RUN_PANELS_STORAGE_KEY = "magi.runPanelsOpen";
const RUN_PANELS_KEEP = 50;
let restoringRunPanels = false;

function runPanelOpen(runId, key) {
  const entry = loadCollapsed(RUN_PANELS_STORAGE_KEY)[runId];
  return Boolean(entry && typeof entry === "object" && entry[key] === true);
}

function setRunPanelOpen(runId, key, open) {
  if (restoringRunPanels) return;
  const all = loadCollapsed(RUN_PANELS_STORAGE_KEY);
  const entry = all[runId] && typeof all[runId] === "object" ? all[runId] : {};
  if (entry[key] === open || (!open && entry[key] === undefined)) return;
  entry[key] = open;
  delete all[runId];
  all[runId] = entry;
  for (const id of Object.keys(all).slice(0, Math.max(0, Object.keys(all).length - RUN_PANELS_KEEP))) delete all[id];
  saveCollapsed(RUN_PANELS_STORAGE_KEY, all);
}

function syncRunPanels(run) {
  const panels = document.querySelectorAll("#view-run details[data-panel]");
  for (const panel of panels) {
    if (panel.dataset.forRun === run.id) continue;
    panel.dataset.forRun = run.id;
    restoringRunPanels = true;
    panel.open = runPanelOpen(run.id, panel.dataset.panel);
    /* toggle fires asynchronously; hold the guard past it. */
    setTimeout(() => { restoringRunPanels = false; }, 0);
  }
  const lines = String(run.instruction || "").split("\n").length;
  setText($("run-task-count"), plural(lines, "line", "lines"));
}

function wireRunPanels() {
  for (const panel of document.querySelectorAll("#view-run details[data-panel]")) {
    panel.addEventListener("toggle", () => {
      const runId = panel.dataset.forRun;
      if (!runId || !state.detail.run || state.detail.run.id !== runId) return;
      setRunPanelOpen(runId, panel.dataset.panel, panel.open);
    });
  }
}

/* ---- run detail: the Report tab as cards -------------------------------- *
 * Drawn from `/api/runs/{id}/report.json` (`report_view.rs`), which holds the
 * judgements; this only lays them out. Open state is kept per run and card in
 * the same store as the record panels, so a periodic refresh never closes a
 * card the operator opened. The raw text stays one toggle away and is also
 * the fallback whenever the view is missing or speaks a schema we do not. */
const REPORT_VIEW_SCHEMA = 1;
const RTONE = { ok: "teal", fail: "rust", warn: "gold", neutral: "ink" };

function reportCardOpen(runId, key, dflt) {
  const entry = loadCollapsed(RUN_PANELS_STORAGE_KEY)[runId];
  const stored = entry && typeof entry === "object" ? entry[`rc:${key}`] : undefined;
  return typeof stored === "boolean" ? stored : dflt;
}

function setReportCardOpen(runId, key, open) {
  const all = loadCollapsed(RUN_PANELS_STORAGE_KEY);
  const entry = all[runId] && typeof all[runId] === "object" ? all[runId] : {};
  entry[`rc:${key}`] = open;
  delete all[runId];
  all[runId] = entry;
  for (const id of Object.keys(all).slice(0, Math.max(0, Object.keys(all).length - RUN_PANELS_KEEP))) delete all[id];
  saveCollapsed(RUN_PANELS_STORAGE_KEY, all);
}

function rtag(text, tone, title) {
  return el("span", { class: "tag rtag", "data-tone": RTONE[tone] || "ink", title: title || null, text });
}

function rcard(runId, key, titleText, tone, dflt, badges, ...body) {
  const open = reportCardOpen(runId, key, dflt);
  const card = el("details", { class: "rcard", "data-tone": tone || "neutral", open: open ? true : null },
    el("summary", { class: "rcard-sum" },
      el("span", { class: "rcard-title card-title", text: titleText }),
      el("span", { class: "rcard-badges" }, badges)),
    el("div", { class: "rcard-body" }, body));
  card.dataset.seen = String(open);
  card.addEventListener("toggle", () => {
    if (String(card.open) === card.dataset.seen) return;   /* creation, not the operator */
    card.dataset.seen = String(card.open);
    setReportCardOpen(runId, key, card.open);
  });
  return card;
}

/* A command's output is long by nature: closed until asked for. */
function routput(text) {
  if (!text) return null;
  return el("details", { class: "rout" }, el("summary", { text: "output" }), el("pre", { class: "rpre", text }));
}

function rcomparison(c) {
  const cmp = c.rerun_comparison;
  if (!cmp) {
    return c.comparison_summary
      ? el("p", { class: "rmeta rwide", text: c.comparison_summary })
      : null;
  }
  const formatAttempt = (a) => {
    if (!a) return null;
    const code = a.code == null ? "none" : String(a.code);
    const meta = [
      `attempt ${a.attempt}`,
      `exit ${code}`,
      `${a.duration_ms || 0}ms`,
      a.artifact || null,
    ].filter(Boolean).join(" · ");
    const ex = a.extraction || {};
    const verdict = ex.kind === "confirmed"
      ? `terminal: ${(ex.failures || []).map((f) => f.suite ? `${f.suite} ${f.test}` : f.test).join(", ")}`
      : `terminal: unknown${ex.reason ? ` (${ex.reason})` : ""}`;
    const inter = a.intermediate || {};
    const notes = [];
    if (inter.try_failure_count) notes.push(`${inter.try_failure_count} TRY failure(s)`);
    if (inter.flaky_count) notes.push(`${inter.flaky_count} FLAKY`);
    if (inter.cancelled) notes.push(inter.not_run_count ? `cancelled (${inter.not_run_count} not run)` : "cancelled");
    if ((inter.long_running || []).length) notes.push(`long-running: ${inter.long_running.join(", ")}`);
    return el("div", { class: "rblock" },
      el("p", { class: "rmeta", text: `${meta} — ${verdict}${notes.length ? ` [${notes.join("; ")}]` : ""}` }),
      a.excerpt ? el("pre", { class: "rpre", text: a.excerpt }) : null);
  };
  return el("div", { class: "rwide" },
    c.comparison_summary ? el("p", { class: "rmeta", text: c.comparison_summary }) : null,
    el("details", { class: "rout" },
      el("summary", { text: "attempts 1 & 2 comparison" }),
      formatAttempt(cmp.first),
      formatAttempt(cmp.second)));
}

function rcommands(list) {
  return el("ul", { class: "rlist" }, (list || []).map((c) => el("li", { class: "rrow" },
    rtag(c.state === "pass" ? "pass" : c.state === "blocked" ? "blocked" : c.state === "warn" ? "warn" : "FAIL",
      c.state === "pass" ? "ok" : c.state === "fail" ? "fail" : "warn"),
    el("code", { class: "rmono", text: c.command }),
    c.artifact ? el("span", { class: "rmeta rmono", text: c.artifact }) : null,
    rcomparison(c),
    routput(c.output_tail))));
}

function rlines(lines) {
  return el("ul", { class: "rlist" }, (lines || []).map((l) => el("li", { class: "rrow rnote", text: l })));
}

const GRAFT_STATE = {
  adopted: ["adopted", "ok", "The fixer's report names this as ported. The diff is what actually changed."],
  rejected: ["declined", "warn", "The fixer chose not to port this."],
  unreported: ["not confirmed", "warn", "The fixer's report does not mention this; it may not have been ported."],
  unknown: ["unknown", "neutral", "No fixer report is available to confirm this."],
};
const GRAFT_UNAVAILABLE = {
  artifact_missing: "the stored artifact is missing",
  unreadable_output: "the stored output could not be read",
  no_post_commit: "no post-graft commit was recorded",
  legacy_record: "this run was recorded before graft details were kept",
};

/* Everything here is agent-authored text, so it only ever reaches the DOM
   through `text` / `textContent` or the server's markdown tree. */
function renderGraft(runId, g) {
  const lines = g.lines != null ? `${g.lines} changed lines` : "changed lines unavailable";
  const diffBox = el("pre", { class: "rpre", text: "" });
  const diff = g.diff_available
    ? el("details", { class: "rout" }, el("summary", { text: "graft diff" }), diffBox)
    : null;
  if (diff) {
    let loaded = false;
    diff.addEventListener("toggle", () => {
      if (!diff.open || loaded) return;
      loaded = true;
      // The loaded guard makes this a first-expansion placeholder only.
      diffBox.textContent = "loading…";
      request(API.graftDiff(runId)).then((r) => r.text())
        .then((t) => { diffBox.textContent = t || "(empty diff)"; })
        .catch((e) => { loaded = false; diffBox.textContent = `diff unavailable: ${e.message}`; });
    });
  }
  const unavailable = (g.unavailable || []).map((u) =>
    `${u.what}: ${GRAFT_UNAVAILABLE[u.reason] || u.reason}`);
  return [
    el("p", { class: "rmeta", text: [
      g.agent ? `ported by ${g.agent}` : "no agent answered",
      g.winner ? `onto winner ${g.winner}` : null,
      (g.sources || []).length ? `from ${g.sources.join(", ")}` : null,
      lines,
    ].filter(Boolean).join(" · ") }),
    g.reason ? el("p", { class: "rmeta rwarn", text: `rolled back: ${g.reason}` }) : null,
    (g.handovers || []).length ? rlines(g.handovers.map((h) => `handover ${h.from} → ${h.to}${h.reason ? `: ${h.reason}` : ""}`)) : null,
    (g.requested || []).length
      ? el("div", { class: "rblock" },
        el("p", { class: "rmeta", text: `requested ${g.requested.length} · confirmed adopted ${g.adopted_count} · declined ${g.rejected_count} · unconfirmed ${g.unconfirmed_count}` }),
        el("ul", { class: "rlist" }, g.requested.map((r) => {
          const st = GRAFT_STATE[r.state] || GRAFT_STATE.unknown;
          return el("li", { class: "rrow" },
            rtag(st[0], st[1], st[2]),
            el("strong", { text: `${r.id}` }),
            el("span", { class: "rwide", text: r.text }),
            r.why ? el("span", { class: "rmeta", text: `why: ${r.why}` }) : null);
        })))
      : null,
    (g.notes_md || []).length
      ? el("details", { class: "rout" }, el("summary", { text: "what the fixer says it ported" }), mdBlock("rturn-body", g.notes_md)) : null,
    (g.reasoning_md || []).length
      ? el("details", { class: "rout" }, el("summary", { text: "fixer reasoning" }), mdBlock("rturn-body", g.reasoning_md)) : null,
    diff,
    g.recovered ? el("p", { class: "rmeta", text: "Details recovered from the run's stored prompt and output." }) : null,
    unavailable.length ? rlines(unavailable.map((u) => `unavailable — ${u}`)) : null,
  ];
}

const SEV_LABEL = { blocker: "Major", major: "Major", minor: "Minor", nit: "Nit" };
const SEV_TONE = { blocker: "fail", major: "fail", minor: "warn", nit: "neutral" };
const FINDING_STATE = {
  fixed: ["fixed (reported)", "ok", "The fixer reported acting on this; a later review has not confirmed it."],
  declined: ["declined", "warn", "The fixer chose not to act on this."],
  open: ["open", "neutral", null],
};

function renderFinding(f) {
  const sev = f.severity;
  const st = FINDING_STATE[f.state] || FINDING_STATE.open;
  const where = f.file ? `${f.file}${f.line ? `:${f.line}` : ""}` : null;
  return el("li", { class: "rfinding", "data-state": f.state || "open", "data-blocking": f.blocking ? "1" : "0" },
    el("div", { class: "rfinding-top" },
      sev ? rtag(SEV_LABEL[sev] || sev, SEV_TONE[sev] || "neutral") : null,
      sev === "blocker" ? rtag("Blocker", "fail", "Must fix before merge") : null,
      f.blocking ? rtag("blocking", "fail", "Holds the merge") : null,
      rtag(st[0], st[1], st[2]),
      el("span", { class: "finding-id", text: f.id })),
    f.title ? el("div", { class: "rfinding-title", text: f.title }) : null,
    where ? el("div", { class: "finding-where", text: where }) : null,
    f.declined_why ? el("div", { class: "rfinding-why", text: `Declined: ${f.declined_why}` }) : null);
}

function reviewVoteBadge(vote) {
  return vote ? voteTag(vote) : rtag("no vote", "warn");
}

function renderRound(runId, r) {
  const e2eTone = { pass: r.e2e && r.e2e.flaked ? "warn" : "ok", fail: r.e2e && r.e2e.build_failed ? "warn" : "fail", blocked: "warn", deferred: "warn", not_configured: "neutral" };
  const e2eText = { pass: r.e2e && r.e2e.flaked ? "e2e pass on rerun (flake)" : "e2e pass", fail: "e2e FAIL", blocked: "e2e blocked", deferred: "e2e deferred", not_configured: "no e2e" };
  const e2e = r.e2e || {};
  const badges = [
    rtag(r.status, r.tone),
    rtag(e2eText[e2e.state] || "e2e ?", e2eTone[e2e.state] || "neutral",
      e2e.build_failed ? "Build or link failure, not a verdict on the patch"
        : e2e.flaked ? "A command failed, then passed when run again on the same commit"
          : e2e.defer_reason || null),
  ];
  if (r.verdict) badges.push(rtag(r.verdict.label, r.verdict.vote === "approve" ? "ok" : r.verdict.vote === "reject" ? "fail" : "warn"));
  if (r.verdict && r.verdict.split) badges.push(rtag("panel split", "warn"));
  const fix = r.fix;
  let fixLine = null;
  if (fix) {
    fixLine = fix.report_lost
      ? `fix: adoption report lost (${fix.report_lost}); tree ${fix.tree_changed ? "changed" : "unchanged"}`
      : `fix: ${fix.addressed} reported addressed / ${fix.rejected} declined, tree ${fix.tree_changed ? "changed" : "unchanged"}`;
    if (!fix.committed) fixLine += " (NO COMMIT)";
    if (fix.continuation) fixLine += ` [${fix.continuation}]`;
  }
  const meta = `${r.raised} finding(s), ${r.blocking} blocking · @ ${r.head}${r.verified_head ? ` (verified @ ${r.verified_head})` : ""}`
    + (r.verified_at ? ` · verified ${r.verified_at}` : "")
    + (e2e.retried ? " · e2e retried once" : "");
  return rcard(runId, `review:${r.round}`, `Round ${r.round}`, r.tone, r.default_open, badges,
    el("p", { class: "rmeta", text: meta }),
    (r.missing || []).length ? el("p", { class: "rmeta", text: `${r.answered}/${r.expected} reviewers answered (${r.missing.join(", ")})` }) : null,
    fixLine ? el("p", { class: "rmeta", text: fixLine }) : null,
    (r.commands || []).length ? rcommands(r.commands) : null,
    (r.findings || []).length
      ? el("ul", { class: "rfindings" }, r.findings.map(renderFinding))
      : el("p", { class: "rmeta", text: "No findings." }),
    (r.reviewers || []).length
      ? el("ul", { class: "rlist" }, r.reviewers.map((x) => el("li", { class: "rrow" },
        el("strong", { text: `review-${x.reviewer} (${x.agent})` }),
        reviewVoteBadge(x.final_vote || x.vote),
        x.failed ? el("span", { class: "rwide", text: `failed: ${x.failed}` }) : null,
        x.final_vote && x.final_vote !== x.vote
          ? el("span", { class: "rmeta", text: `initial: ${(x.vote || "no vote").replace(/_/g, " ")}` }) : null,
        x.reason_md ? mdBlock("rturn-body rwide", x.reason_md) : null)))
      : null,
    (r.reconsideration || []).length
      ? el("div", null, el("p", { class: "rmeta", text: "reconsideration" }),
        el("ul", { class: "rlist" }, r.reconsideration.map((x) => el("li", { class: "rrow" },
          el("strong", { text: `review-${x.reviewer}` }), reviewVoteBadge(x.vote),
          x.reason_md ? mdBlock("rturn-body rwide", x.reason_md)
            : x.reason ? el("div", { class: "rwide rnote", text: x.reason }) : null))))
      : null);
}

function renderSection(runId, s) {
  const key = s.kind + (s.key ? `:${s.key}` : "");
  const card = (badges, ...body) => rcard(runId, key, s.title, s.tone, s.default_open, badges, ...body);
  switch (s.kind) {
    case "candidates":
      return card([rtag(plural((s.items || []).length, "candidate", "candidates"), "neutral")],
        el("ul", { class: "rlist" }, (s.items || []).map((c) => el("li", { class: "rrow" },
          el("strong", { text: c.label }),
          el("span", { class: "rmono", text: c.agent }),
          rtag(c.state.replace(/_/g, " "), c.state === "failed" ? "fail" : c.state === "changed" ? "ok" : "warn"),
          c.winner ? rtag("winner", "ok") : null,
          c.provisional_winner ? rtag("provisional", "warn", "Leads, but the panel did not reach quorum") : null,
          el("span", { class: "rmeta", text: `${c.files} files, ${c.commits} commits, ${c.duration_secs}s` }),
          c.detail ? el("div", { class: "rwide rnote", text: c.detail }) : null))));
    case "judging": {
      const rounds = s.rounds || [];
      const deliberationRounds = rounds.length ? rounds.map((r) => el("div", { class: "rblock" },
        el("p", { class: "rmeta", text: `deliberation round ${r.round}` }),
        (r.turns || []).map((t, idx) => {
          const tentativeBadge = rtag(t.tentative ? `→ ${t.tentative}` : "→ -", "neutral");
          const bodyEl = (t.body && t.body.trim())
            ? mdBlock("rturn-body", t.body_md)
            : el("p", { class: "rmeta", text: "(no argument recorded)" });
          return rcard(runId, `deliberation:${r.round}:${t.judge}:${idx}`, `judge ${t.judge} (${t.agent})`, "neutral", false, [tentativeBadge], bodyEl);
        }))) : null;
      return card([],
        el("ul", { class: "rlist" }, (s.judges || []).map((j) => el("li", { class: "rrow" },
          el("strong", { text: `judge ${j.judge} (${j.agent})` }),
          rtag(j.failed || !j.ranking ? "no ranking" : `ranking ${j.ranking}`, j.failed || !j.ranking ? "warn" : "neutral"),
          j.confidence != null ? el("span", { class: "rmeta", text: `confidence ${j.confidence}` }) : null,
          j.failed ? el("div", { class: "rwide", text: j.failed }) : null,
          Object.entries(j.reasons_md || {}).map(([candidate, nodes]) =>
            el("details", { class: "rout" }, el("summary", { text: `candidate ${candidate}: reasoning` }),
              mdBlock("rturn-body", nodes)))))),
        (s.deliberation || []).length ? rlines(s.deliberation) : null,
        deliberationRounds,
        (s.votes || []).length ? el("ul", { class: "rlist" }, s.votes.map((v) => el("li", { class: "rrow" },
          el("strong", { text: `judge ${v.judge} (${v.agent})` }),
          rtag(`final choice ${v.vote}`, v.vote === "?" ? "warn" : "neutral"),
          v.changed ? el("span", { class: "rmeta", text: "changed after deliberation" }) : null))) : null);
    }
    case "tally": {
      const t = s.tally;
      /* The verdict is only a verdict when the panel met quorum. */
      const badges = [t.decided ? rtag(`winner ${t.winner}`, "ok") : rtag(`provisional ${t.winner}`, "warn", "No quorum: not a decision")];
      if (!t.decided) badges.push(rtag("below quorum", "fail"));
      const first = Object.entries(t.first_choice || {}).map(([k, v]) => `${k}:${v}`).join("  ");
      return card(badges, rlines([
        t.uncontested ? `judging not needed — ${t.uncontested}` : `judges ${t.present}/${t.judges} present${t.quorum ? ` (${t.quorum} required)` : ""}`,
        t.uncontested ? null : `first choice ${first}`,
        t.uncontested ? null : `initial: ${t.initial}`,
        t.uncontested ? null : `after votes: ${t.unanimous_final ? "unanimous" : "still split"} (${t.changed_votes} moved)`,
        t.tie_break ? `tie break: ${t.tie_break}` : null,
        (t.rate_limited || []).length ? `rate limited: ${t.rate_limited.join(", ")}` : null,
      ].filter(Boolean)));
    }
    case "notes":
      return card([rtag(String((s.lines || []).length), s.tone)], rlines(s.lines));
    case "graft":
      return card([rtag(String(s.graft.outcome || "").replace(/_/g, " "), s.graft.outcome === "applied" ? "ok" : "warn")],
        ...renderGraft(runId, s.graft));
    case "review": {
      const rounds = s.rounds || [];
      return card([rtag(plural(rounds.length, "round", "rounds"), "neutral")],
        s.handed_off ? el("p", { class: "rmeta rwarn", text: s.handed_off }) : null,
        el("div", { class: "rrounds" }, rounds.map((r) => renderRound(runId, r))));
    }
    case "operator_fixes":
      return card([], (s.requests || []).map((req) => el("div", { class: "rblock" },
        linkify(el("p", { class: "rmeta" }), `${req.requested_at}${req.stale ? " · stale head" : ""} — ${req.reason}`),
        rlines((req.findings || []).map((f) => `${f.id} [${f.severity}] ${f.title}: ${f.outcome}${f.why ? ` (${f.why})` : ""}`)),
        req.follow_up_review_run ? el("p", { class: "rmeta", text: `re-verified by run ${req.follow_up_review_run}` })
          : req.unverified_commit ? el("p", { class: "rmeta rwarn", text: "committed, but the follow-up review could not be opened" }) : null)));
    case "base_sync": {
      const b = s.base_sync;
      const label = { already_in: "already in base", conflict: "conflict", exhausted: "synchronization allowance exhausted", resource_wait: "resource wait", in_sync: "in sync", behind: `${b.behind} behind` }[b.state] || b.state;
      return card([rtag(label, s.tone)], rlines([
        `${b.base_branch} @ ${b.tip}${b.attempts ? ` (interval ${b.episode_used}/${b.episode_limit}; lifetime ${b.attempts} synchronization attempt(s))` : ""}`,
        b.already_in ? `already in ${b.base_branch} as ${b.already_in}` : null,
        b.conflict ? `stopped: ${b.conflict}` : null,
        b.next_action ? `next: ${b.next_action}` : null,
      ].filter(Boolean)));
    }
    case "pre_gate":
      return card([rtag((s.commands || []).every((c) => c.state === "pass") ? "pass" : "warn", s.tone)],
        rcommands(s.commands), s.committed ? el("p", { class: "rmeta", text: `committed mechanical fixes @ ${s.committed}` }) : null);
    case "verification":
      return card([rtag(s.passed ? "pass" : "fail", s.tone)],
        s.commit ? el("p", { class: "rmeta", text: `@ ${s.commit}` }) : null,
        rcommands(s.commands));
    case "gate":
      return card([rtag(s.status.replace(/_/g, " "), s.tone)],
        s.commands && s.commands.length ? rcommands(s.commands) : el("p", { class: "rmeta", text: "no gate commands configured" }));
    case "merge": {
      const m = s.merge;
      return card([rtag(m.state.replace(/_/g, " "), s.tone)], rlines([
        `mode ${m.mode}`, m.detail || null,
        m.branch ? `branch ${m.branch} still exists, unmerged` : null,
        m.squash_caveat ? "pass an explicit commit message — a squash merge otherwise inherits the placeholder subject" : null,
        (m.red_at_merge || []).length ? `merged with red checks: ${m.red_at_merge.join(", ")}` : null,
      ].filter(Boolean)));
    }
    case "followups":
      return card([rtag(String((s.items || []).length), "neutral")], rlines((s.items || []).map((f) => `${f.task} ${(f.findings || []).join(", ")}`)));
    case "release_bump": {
      const b = s.bump;
      return card([rtag(`automerge ${b.automerge.replace(/_/g, " ")}`, s.tone)], rlines([
        b.version ? `version v${b.version}` : null, b.pr_url ? `pr ${b.pr_url}` : null,
        b.skipped ? `SKIPPED (no release was made): ${b.skipped}` : null,
        b.problem, b.action_required ? `action required: ${b.action_required}` : null,
      ].filter(Boolean)));
    }
    case "winner_worktree":
      return card(s.provisional ? [rtag("provisional", "warn", "The panel did not reach quorum")] : [],
        el("p", { class: "rmeta rmono", text: s.worktree }), el("p", { class: "rmeta rmono", text: `branch ${s.branch}` }));
    case "jobs":
      return card([rtag(String((s.groups || []).reduce((n, g) => n + (g.jobs || []).length, 0)), "neutral")],
        s.empty_note ? el("p", { class: "rmeta", text: s.empty_note }) : null,
        (s.groups || []).map((g) => el("div", { class: "rblock" },
          el("p", { class: "rmeta rmono", text: `${g.node}/${g.seat}` }),
          el("ul", { class: "rlist" }, (g.jobs || []).map((j) => el("li", { class: "rrow" },
            rtag(j.status, j.status === "completed" ? "ok" : j.status === "failed" ? "fail" : "warn"),
            j.exit_code != null ? el("span", { class: "rmeta", text: `exit ${j.exit_code}` }) : null,
            j.round != null ? el("span", { class: "rmeta", text: `round ${j.round}` }) : null,
            j.checked_at ? el("span", { class: "rmeta", text: `checked ${j.checked_at}` }) : null,
            el("code", { class: "rmono", text: j.description }),
            routput(j.result_summary)))))),
        el("p", { class: "rmeta", text: s.coverage }));
    default:
      /* A kind this build does not know: say so rather than drop it. */
      return card([], el("p", { class: "rmeta", text: `(unknown section: ${s.kind})` }));
  }
}

function archivedSeatEvidence(runId) {
  const body = el("div", { class: "rmeta", text: "Open to load archived diffs." });
  const details = el("details", { class: "rout" },
    el("summary", { text: "archived seat diffs" }), body);
  details.addEventListener("toggle", async () => {
    if (!details.open || details.dataset.loaded) return;
    details.dataset.loaded = "true";
    try {
      const response = await fetch(API.seatEvidence(runId));
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      const heads = await response.json();
      clear(body);
      for (const [head, seat] of Object.entries(heads)) {
        append(body, [el("div", {}, el("a", {
          href: API.seatDiff(runId, head),
          target: "_blank", rel: "noopener", text: `${seat} ${head}`,
        }))]);
      }
      if (!Object.keys(heads).length) body.textContent = "No archived seat diffs.";
    } catch (error) {
      body.textContent = `Archived evidence unavailable: ${error.message}`;
      delete details.dataset.loaded;
    }
  });
  return details;
}

function renderReportCards() {
  const view = state.detail.reportView;
  const box = $("run-report-cards");
  const raw = $("run-report");
  const note = $("run-report-note");
  const toggle = $("report-raw-toggle");
  let reason = null;
  if (!view) {
    if (state.detail.reportLoading && state.detail.report == null) {
      setText(raw, "Loading report…");
      show(box, false);
      show(raw, true);
      show(toggle, false);
      show(note, false);
      return;
    }
    reason = null;
  } else if (view.error) {
    reason = `Structured report unavailable (${view.error}); showing the raw text.`;
  } else if (view.schema !== REPORT_VIEW_SCHEMA || !Array.isArray(view.sections)) {
    reason = `Structured report schema ${view.schema} is not understood; showing the raw text.`;
  }
  const runId = state.detail.id;
  const cards = Boolean(view) && !reason && !state.rawReport;
  setAttr(toggle, "aria-pressed", String(state.rawReport));
  setText(toggle, state.rawReport ? "Cards" : "Raw");
  show(toggle, !reason);
  setText(note, reason || "");
  show(note, Boolean(reason));
  show(box, cards);
  show(raw, !cards);
  show($("wrap-toggle"), !cards);
  if (!cards) {
    setText(raw, state.detail.report ?? "Loading text report…");
    return;
  }
  /* Rebuild only when the data moved, so a refresh does not disturb a card
     the operator is reading. */
  const sig = `${runId}\n${JSON.stringify(view)}`;
  if (box.dataset.sig === sig) return;
  box.dataset.sig = sig;
  const h = view.header || {};
  clear(box);
  append(box, [
    el("div", { class: "rhead" },
      rtag(h.status || "", h.tone || "neutral"),
      h.unmerged_by_design ? rtag("not landed by design", "neutral") : null,
      h.needs_attention ? rtag("needs a human", "warn") : null,
      el("span", { class: "rmeta", text: `${h.repo || ""} (${h.base_branch || ""} @ ${h.base_commit || ""}) · created ${h.created || ""}` }),
      h.task ? el("div", { class: "rwide", text: h.task }) : null,
      h.startup ? el("div", { class: "rwide rnote", text: h.startup }) : null,
      h.startup_failure ? el("div", { class: "rwide rnote rwarn", text: `startup failure: ${h.startup_failure}` }) : null,
      h.state_dir ? el("div", { class: "rwide rmono", text: `state ${h.state_dir}` }) : null,
      h.origin ? el("div", { class: "rmeta", text: h.origin }) : null),
    view.active_seats ? el("details", { class: "rout" }, el("summary", { text: "active seats" }), el("pre", { class: "rpre", text: view.active_seats })) : null,
    view.sections.filter((s) => s.kind === "tally").map((s) => renderSection(runId, s)),
    view.sections.filter((s) => s.kind !== "tally").map((s) => renderSection(runId, s)),
    archivedSeatEvidence(runId),
  ]);
}

/* Display observations never become control evidence. The full detail loader
   owns approval freshness and retains its paired core/evidence guard. */
let progressFlight = null;
let progressAttemptAt = 0;
function progressElapsed(start, end = Date.now()) {
  const ms = Date.parse(start || "");
  if (!Number.isFinite(ms)) return "unknown";
  const secs = Math.max(0, Math.floor((end - ms) / 1000));
  if (secs < 60) return `${secs}s`;
  if (secs < 3600) return `${Math.floor(secs / 60)}m ${secs % 60}s`;
  return `${Math.floor(secs / 3600)}h ${Math.floor(secs % 3600 / 60)}m`;
}
function progressSnapshot(run) {
  const observation = state.detail.progressObservation;
  return observation && observation.id === run.id && observation.updated_at === run.updated_at
    ? observation : run;
}
async function observeRunProgress(force = false) {
  const detail = state.detail, run = detail.run;
  if (document.hidden || state.route.name !== "run" || !run || run.isShell || run.done || progressFlight) return;
  if (!force && Date.now() - progressAttemptAt < 30000) return;
  progressAttemptAt = Date.now();
  const request = runDetailRequests.get(run.id);
  const observedSince = Date.now();
  const controller = new AbortController();
  const deadline = setTimeout(() => controller.abort(), 15000);
  const flight = getJson(`${API.run(run.id)}/progress`, { signal: controller.signal, priority: "low" });
  progressFlight = flight;
  try {
    const observation = await flight;
    // Navigation and newer full reads invalidate even a same-id observation.
    if (state.detail !== detail || detail.run !== run || runDetailRequests.get(run.id) !== request) return;
    if (observation.updated_at !== run.updated_at) {
      if (!detail.evidencePending) loadRun(run.id, { background: true });
      return;
    }
    const previousLive = progressSnapshot(run).live;
    detail.progressObservation = observation;
    detail.progressObservedAt = observedSince;
    renderRunProgress(run);
    if (previousLive !== observation.live) renderActive(run);
  } catch {
    // Keep the last successful observation with its original age.
    tickRunProgress();
  } finally {
    clearTimeout(deadline);
    if (progressFlight === flight) progressFlight = null;
  }
}
// Presentation only: these symbols never supply approval or liveness evidence.
function progressOverall(run, live) {
  const status = displayedRunStatus(run);
  if (["superseded", "stale"].includes(status)) return [status, "⊘"];
  if (run.waiting || status === "waiting") return ["waiting", "Ⅱ"];
  if (run.resource_block || run.parked || ["blocked", "parked"].includes(status)) return ["held", "■"];
  if (run.resource_wait) return ["waiting", "Ⅱ"];
  if (["failed", "stalled"].includes(status)) return ["failed", "×"];
  if (run.done) return ["complete", "✓"];
  if (live === "dead") return ["exited", "⊘"];
  if (live !== "live") return ["unknown", "?"];
  return ["active", "▸"];
}
function progressImplementers(run, phase, live) {
  if (phase.state === "skipped" || run.progress?.review_only) return [];
  const seats = new Map(Object.entries(run.active || {}).filter(([, seat]) => seat.node === "implement"));
  const items = (run.candidates || []).map(c => {
    const key = `implement-${c.label}`;
    const seat = seats.get(key);
    seats.delete(key);
    const recorded = c.duration_ms > 0 || c.failed != null || c.verified_noop != null;
    const state = seat ? (phase.state === "current" && live === "live" ? "running" : "paused")
      : c.failed != null ? "failed" : recorded ? "complete" : "unrecorded";
    return { key, label: `Candidate ${c.label}`, state, start: seat?.started_at,
      duration: recorded ? c.duration_ms : null };
  });
  for (const [key, seat] of seats) items.push({key, label: key,
    state: phase.state === "current" && live === "live" ? "running" : "paused", start: seat.started_at});
  return items;
}
const PROGRESS_STEP_MS = 450;
function flashProgressPhase(row) {
  // CSS animation events may never arrive when folded, hidden or motion is reduced.
  // Keep the transient state bounded independently of animation delivery.
  clearTimeout(row.progressChangeTimer);
  row.style.setProperty("--progress-step-duration", `${PROGRESS_STEP_MS}ms`);
  setAttr(row, "data-changed", "1");
  row.progressChangeTimer = setTimeout(() => row.removeAttribute("data-changed"), PROGRESS_STEP_MS);
}
function progressRow() {
  const marker = el("span", { class: "progress-marker", "aria-hidden": "true" });
  const title = el("strong");
  const detail = el("span", { class: "progress-detail" });
  const items = el("ul", { class: "progress-implementers" });
  const row = el("li", {}, marker, el("div", {}, title, detail, items));
  row.refs = { marker, title, detail, items };
  return row;
}
function renderRunProgress(run) {
  const box = $("run-progress");
  if (!box) return;
  const ready = run && !run.isShell && run.progress;
  show(box, Boolean(ready));
  show($("progress-pipeline"), Boolean(ready));
  if (!ready) return;
  const snapshot = progressSnapshot(run);
  const p = snapshot.progress;
  setText($("progress-activity"), p.activity);
  const live = snapshot.live;
  const [overall, glyph] = progressOverall(run, live);
  setAttr(box, "data-state", overall);
  setText($("progress-state-marker"), glyph);
  const current = p.phases.filter(p => ["current", "paused", "unconfirmed"].includes(p.state)).map(p => p.label).join(", ");
  const announcement = JSON.stringify([overall, displayedRunStatus(run), current]);
  if (box.dataset.run === run.id && box.dataset.announcement !== announcement) {
    setText($("progress-announcement"), `${run.status} · ${overall}${current ? ` · ${current}` : ""}`);
  } else if (box.dataset.run !== run.id) {
    setText($("progress-announcement"), "");
  }
  const sameRun = box.dataset.run === run.id;
  box.dataset.run = run.id;
  box.dataset.announcement = announcement;
  syncList($("progress-phases"), p.phases, phase => phase.key, progressRow, (row, phase) => {
    const names = { complete: "Complete", failed: "Failed", unconfirmed: "Last recorded phase", current: "Current", paused: "Paused", recorded: "Recorded", skipped: "Not applicable", unrecorded: "Unrecorded", upcoming: "Upcoming", unknown: "Unknown" };
    const previous = row.dataset.state;
    if (sameRun && previous && previous !== phase.state) flashProgressPhase(row);
    else if (!sameRun) setAttr(row, "data-changed", null);
    setAttr(row, "data-state", phase.state);
    setAttr(row, "aria-current", phase.state === "current" || phase.state === "paused" ? "step" : null);
    setText(row.refs.marker, { complete: "✓", failed: "!", unconfirmed: "?", recorded: "◆", current: "●", paused: "Ⅱ", skipped: "−", unrecorded: "–", upcoming: "○", unknown: "?" }[phase.state]);
    setText(row.refs.title, `${phase.label} · ${names[phase.state] || phase.state}`);
    setText(row.refs.detail, phase.detail);
    const items = phase.key === "implement" ? progressImplementers(run, phase, live) : [];
    syncList(row.refs.items, items, item => item.key, () => {
      const mark = el("span", { "aria-hidden": "true" }), name = el("strong"), status = el("span"), age = el("span", { class: "progress-seat-age" });
      const child = el("li", {}, mark, name, status, age);
      child.refs = { mark, name, status, age };
      return child;
    }, (child, item) => {
      setAttr(child, "data-state", item.state);
      setText(child.refs.mark, {running: "▸", paused: "Ⅱ", failed: "×", complete: "✓", unrecorded: "–"}[item.state]);
      setText(child.refs.name, item.label);
      setText(child.refs.status, item.state);
      if (item.start) {
        child.refs.age.dataset.progressStart = item.start;
        child.refs.age.dataset.progressEnd = run.done || live === "dead" ? run.updated_at : "";
      } else {
        delete child.refs.age.dataset.progressStart;
        delete child.refs.age.dataset.progressEnd;
        setText(child.refs.age, item.duration != null ? `${Math.floor(item.duration / 1000)}s recorded` : "Duration unrecorded");
      }
    });
  });
  const rounds = p.rounds || [];
  syncList($("progress-rounds"), rounds, r => String(r.round), progressRow, (row, round) => {
    setText(row.refs.marker, "↳");
    setText(row.refs.title, `Review round ${round.round} · recorded`);
    setText(row.refs.detail, round.detail);
  });
  const events = (run.events || []).slice(-1);
  syncList($("progress-recent"), events, e => JSON.stringify([e.at, e.node, e.message]), () => {
    const age = el("time"), node = el("strong"), message = el("span");
    const row = el("li", {}, el("div", {}, node, age), message);
    row.refs = { age, node, message };
    return row;
  }, (row, event) => {
    setText(row.refs.node, event.node || "Event");
    setText(row.refs.message, event.message || "");
    row.refs.age.dataset.progressAgo = event.at;
    setAttr(row.refs.age, "datetime", event.at);
    setAttr(row.refs.age, "title", event.at);
  });
  show($("progress-recent"), events.length > 0);
  const via = state.route.taskId ? `#/queue/${encodeURIComponent(state.route.taskId)}/runs/` : "#/runs/";
  setAttr($("progress-timeline"), "href", `${via}${encodeURIComponent(run.id)}/timeline`);
  tickRunProgress();
}
function tickRunProgress() {
  if (document.hidden || state.route.name !== "run") return;
  const run = state.detail.run;
  if (!run || run.isShell || !$("run-progress")) return;
  const snapshot = progressSnapshot(run);
  const observed = state.detail.progressObservedAt;
  const old = !observed || Date.now() - observed > 65000;
  const driver = snapshot.live === "live" ? "Driver confirmed" : snapshot.live === "dead" ? "Driver exited" : "Driver unconfirmed";
  setText($("progress-connection"), state.streamOpen ? "Stream connected" : "Reconnecting · snapshots may be old");
  setText($("progress-freshness"), `${progressElapsed(run.created_at, run.done ? Date.parse(run.updated_at) : Date.now())} ${run.done ? "recorded span" : "since start"} · ${driver} · ${observed ? `checked ${progressElapsed(new Date(observed).toISOString())} ago` : "checking observation"}${old ? " · observation is old" : ""}`);
  setAttr($("run-progress"), "data-observation-old", old ? "true" : null);
  for (const age of $("progress-pipeline").querySelectorAll("[data-progress-start]")) {
    setText(age, `${progressElapsed(age.dataset.progressStart, age.dataset.progressEnd ? Date.parse(age.dataset.progressEnd) : Date.now())} ${age.dataset.progressEnd ? "at last record" : "elapsed"}`);
  }
  for (const age of $("run-progress").querySelectorAll("[data-progress-ago]")) setText(age, `${progressElapsed(age.dataset.progressAgo)} ago`);
}
function tickSeatClocks() {
  if (document.hidden || state.route.name !== "run") return;
  const run = state.detail.run;
  if (!run) return;
  const live = progressSnapshot(run).live;
  for (const age of document.querySelectorAll("#run-active [data-seat-start]")) {
    const end = run.done || live === "dead" ? Date.parse(run.updated_at) : Date.now();
    setText(age, `${progressElapsed(age.dataset.seatStart, end)} ${run.done || live === "dead" ? "at last record" : "elapsed"} · ${age.dataset.seatBudget}s budget`);
  }
}

function renderRunDetail() {
  const run = state.detail.run;
  const report = state.detail.report;

  $("run-report").dataset.wrap = state.wrap ? "1" : "0";
  applyRunTab();
  renderReportCards();
  renderRunProgress(run);

  if (!run || run.isShell) {
    const summary = (state.runs || []).find((r) => r.id === state.detail.id);
    if (summary) {
      const parkedNow = isWaiting(summary) || openFor(summary.id).length > 0;
      const status = parkedNow && summary.badge_status !== "superseded" && summary.badge_status !== "stale" ? "waiting" : displayedRunStatus(summary);
      const head = $("run-status");
      clear(head);
      head.append(chip(status, RUN_STATUS));
      setText($("run-h"), summary.task_title || summary.id);
      setText($("run-meta"), `${shortId(summary.id)} · ${summary.repo || ""}`);
    } else {
      setText($("run-h"), "Loading run\u2026");
      setText($("run-meta"), "");
      clear($("run-status"));
    }
    show($("run-ask-panel"), false);
    show($("run-land-panel"), false);
    show($("run-active-panel"), false);
    for (const panel of ["run-advise-panel", "run-verdict", "run-cands-panel", "run-reviews-panel", "run-passes-panel", "run-handovers-panel", "run-quota-panel"]) show($(panel), false);
    clear($("run-instruction"));
    delete $("run-instruction").dataset.forRun;
    clear($("run-task-box"));
    clear($("run-actions-box"));
    clear($("run-fold-merged-box"));
    clear($("run-delete-box"));
    renderReportCards();
    clear($("run-events"));
    delete $("run-events").dataset.signature;
    show($("run-alert"), false);
    return;
  }

  /* The detail payload carries the run's own status; the list carries the
     derived `waiting`. Prefer whichever says the run is parked, because that
     is the state the operator has to act on. */
  const summary = (state.runs || []).find((r) => r.id === run.id);
  const parkedNow = Boolean(summary && isWaiting(summary)) || openFor(run.id).length > 0;
  const status = parkedNow && run.badge_status !== "superseded" && run.badge_status !== "stale" ?"waiting" : displayedRunStatus(run);
  const meta = RUN_STATUS[status] || {};

  const head = $("run-status");
  clear(head);
  const alertBox = $("run-alert");
  const stalledNow = status === "stalled";
  show(alertBox, stalledNow);
  setText(alertBox, stalledNow ? `\u7dca\u6025 \u00b7 ALERT \u2014 ${(RUN_STATUS.stalled || {}).note || ""}` : "");
  /* A run whose task moved on is not the one to act on anymore, however its
     own chip reads: the list route already says so on the card, but the
     detail page — what an operator actually opens off a notification about a
     blocked or failed run — went on showing a plain red chip with nothing
     anywhere saying a retry had already resolved the work.

     `run.latest_attempt` (added on this route for exactly this) is resolved
     entirely on the server: it already names the task's *current* attempt,
     not just the next one in the chain — an old run superseded by an
     intermediate retry that is itself still Blocked points straight at
     whichever attempt is current — carries that attempt's real id rather
     than a short id this page would have to guess a full one from (two runs
     can share a short suffix), and its own `resolved` flag is read off that
     attempt's actual status on disk rather than off `state.runs`, a client
     cache capped to a page size this route knows nothing about. None of
     that can be reconstructed safely from the run list cache — see the
     review round that put it here.

     Never downgrade a run still moving (`PHASES` or parked): a later
     attempt existing is not proof this one is done trying. */
  const latest = run.latest_attempt && typeof run.latest_attempt.id === "string"
    ? run.latest_attempt
    : null;
  const inFlight = PHASES.includes(status) || status === "waiting";
  const superseded = Boolean(latest && latest.resolved) && !inFlight;

  const statusChip = chip(status, RUN_STATUS);
  setAttr(statusChip, "data-superseded", superseded ? "1" : null);
  head.append(statusChip);
  const stopReason = ["blocked", "stalled", "failed"].includes(status) && run.stop_reason;
  if (stopReason) {
    const reason = el("span", { class: "run-stop-reason", title: stopReason });
    reason.textContent = stopReason;
    head.append(reason);
  }
  // The evidence-based pipeline above the tabs replaces the ordinal rail.
  const note = successorNote(latest, inFlight);
  if (note) head.append(note);
  if (!superseded && !stopReason && meta.note) {
    head.append(linkify(el("p", { class: "card-note" }), meta.note));
  }

  setText($("run-h"), firstLine(run.instruction) || shortId(run.id));

  const created = when(run.created_at);
  const updated = when(run.updated_at);
  const repoName = typeof run.repo === "string" ? run.repo.split(/[\\/]/).filter(Boolean).pop() : "";
  setText($("run-meta"),
    `${shortId(run.id)} \u00b7 ${repoName} \u00b7 ${run.base_branch || ""} \u00b7 started ${created.text} \u00b7 updated ${updated.text}`
    + (run.origin_label ? ` \u00b7 ${run.origin ? "from " : ""}${run.origin_label}` : ""));
  /* The way back to the task whose attempt this is, and how the task fared. */
  taskLine(run);
  setAttr($("run-meta"), "title", `${run.id}\n${run.repo || ""}\nstarted ${created.title}\nupdated ${updated.title}`);

  const instructionEl = $("run-instruction");
  if (instructionEl.dataset.forRun !== run.id) {
    instructionEl.dataset.forRun = run.id;
    renderMd(instructionEl, run.instruction_md);
  }

  syncRunPanels(run);
  if (state.detail.evidenceError) {
    setRunEvidencePending(Boolean(state.detail.evidencePending));
  } else {
    renderAsks(run);
    renderLand(run);
  }
  renderActive(run);
  renderAdvise(run);
  renderVerdict(run);
  renderCandidates(run);
  renderReviews(run);
  renderQuota(run);
  renderHandovers(run);
  renderPasses(run);
  renderTimeline(run);
  renderRunTaskEntry(run);
  if (state.detail.evidenceError || state.detail.evidencePending) {
    setRunEvidencePending(Boolean(state.detail.evidencePending));
  } else {
    renderRunActions(run);
    renderRunFoldMerged(run);
    renderRunDelete(run);
  }

  setText($("run-report"), report === null ? "Loading\u2026" : report);
}

let armedRunDelete = null;
/* Mirrors armedFoldFocused: only the render that just armed the delete
   confirmation moves focus to Cancel, not every periodic redraw after it. */
let armedRunDeleteFocused = null;

function runDeleteReason(run) {
  /* `run.live` is `"live"` / `"dead"` / `"unknown"` (`run::Liveness`) \u2014 a
     daemon claim or `driver_pid` proving one or the other, or neither
     provable. A non-terminal `status` alone is not proof of anything: a
     killed process leaves it stuck (`implementing`, say) forever with
     nobody left to answer for it, and blocking delete on `status` read that
     dead run as still in flight right alongside a genuinely running one.
     The delete route itself still gates on its own daemon check
     independently of this hint. */
  if (run.live === "live") {
    return "This run is still in flight and cannot be deleted.";
  }
  if (run.live === "unknown") {
    return "Whether this run is still in flight could not be confirmed \u2014 check before deleting.";
  }
  if (unfolded(run)) {
    return "Fold the candidate worktrees first \u2014 the button below does it.";
  }
  return null;
}

/* Whether any candidate still holds a worktree and a branch. Delete refuses
   these, and folding is how an operator clears them; before there was a
   button, the deck told a phone to go and run `magi fold` in a terminal. */
function unfolded(run) {
  const candidates = Array.isArray(run.candidates) ? run.candidates : [];
  return candidates.some((c) => !c.folded);
}

let armedFold = null;
/* Which armed run last received the focus-on-arm below, so a periodic
   re-render (loadRun runs every 5s) does not steal focus back to Cancel on
   every redraw — only the render that actually just armed does. */
let armedFoldFocused = null;
let foldBusy = null;
let resumeBusy = null;

/* Fold and resume are opposites and share this row, so the copy has to be
   blunt about it: folding throws away the worktrees a resume would continue
   from. Resume is offered first for that reason. */
function renderRunActions(run) {
  const box = $("run-actions-box");
  if (!box) return;
  clear(box);

  const status = String(run.status || "");
  if (isStale(run) || displayedRunStatus(run) === "parked" || ["stalled", "blocked"].includes(status)) {
    const busy = resumeBusy === run.id;
    const gone = !unfolded(run);
    box.append(
      el("div", { class: "stakes-confirm" },
        el("button", {
          class: "btn",
          type: "button",
          text: busy ? "Resuming\u2026" : "Resume this run",
          disabled: busy || gone,
          onclick: () => resumeRun(run.id),
        }),
        el("p", { class: "card-note", text: run.released_to
          ? `This run's worktree was released to run ${String(run.released_to).split("-").pop()}, which took the branch over. It can no longer be resumed from here; carry on with that run.`
          : gone
          ? "The candidate worktrees are gone, so there is nothing left to continue from. File the task again instead."
          : displayedRunStatus(run) === "parked"
            ? "Nothing failed; the next loop resumes this run. Resume now continues from its last saved node and spends agent calls."
          : isStale(run)
            ? "No process is driving this run. Resume continues from its last saved node and spends agent calls."
            : "Carries on from where it stopped, re-asking only the seats that went missing. It spends agent calls." }),
      ),
    );
  }

  if (!unfolded(run)) return;

  if (armedFold === run.id) {
    const cancel = el("button", {
      class: "btn btn-quiet",
      type: "button",
      text: "Cancel",
      onclick: () => { armedFold = null; renderRunActions(run); },
    });
    box.append(
      el("div", { class: "stakes-confirm" },
        el("p", { class: "stakes-warn", text: "Folding removes this run's worktrees and branches. Anything not committed goes with them, and the run can no longer be resumed." }),
        el("div", { class: "stakes-row" },
          cancel,
          el("button", {
            class: "btn btn-quiet",
            type: "button",
            text: "Yes, fold worktrees",
            onclick: () => foldRun(run.id),
          }),
        ),
      ),
    );
    if (armedFoldFocused !== run.id) {
      armedFoldFocused = run.id;
      requestAnimationFrame(() => cancel.focus({ preventScroll: true }));
    }
  } else {
    armedFoldFocused = null;
    box.append(
      el("div", { class: "stakes-confirm" },
        el("button", {
          class: "btn btn-quiet",
          type: "button",
          text: foldBusy === run.id ? "Folding\u2026" : "Fold worktrees\u2026",
          disabled: foldBusy === run.id,
          onclick: () => { armedFold = run.id; renderRunActions(run); },
        }),
        el("p", { class: "card-note", text: "Frees the disk this run is holding, and is what the delete button is waiting for." }),
      ),
    );
  }
}

async function foldRun(id) {
  armedFold = null;
  foldBusy = id;
  try {
    const out = await postJson(API.foldRun(id));
    ok();
    const n = Number(out.removed_count || 0);
    announce(n > 0
      ? `Folded ${shortId(id)}: ${n} worktree${n === 1 ? "" : "s"} and branches removed.`
      : `Run ${shortId(id)} had nothing left to fold.`);
    closeRunActions();
    cancelDetailSections(`run:${id}:`);
    if (state.detail.id === id) await loadRun(id);
  } catch (error) {
    /* The alert banner sits in normal flow, under the sheet's own top-layer
       backdrop, so it must close first or the failure is unreadable. */
    closeRunActions();
    fail(`Could not fold run ${shortId(id)}: ${error.message}`);
  } finally {
    foldBusy = null;
  }
}

async function resumeRun(id) {
  resumeBusy = id;
  try {
    await postJson(API.resumeRun(id));
    ok();
    announce(`Run ${shortId(id)} is being resumed. The card will follow it.`);
    closeRunActions();
    cancelDetailSections(`run:${id}:`);
    if (state.detail.id === id) await loadRun(id);
  } catch (error) {
    closeRunActions();
    fail(`Could not resume run ${shortId(id)}: ${error.message}`);
  } finally {
    resumeBusy = null;
  }
}

let armedFoldMerged = null;
let foldMergedBusy = null;

/* Covers the gap `magi fold --merged <pr-url>` exists for: a run that
   stopped `blocked` because magi never got as far as opening a pull request
   of its own, which the operator then finished by hand on a pull request
   magi never recorded. Shown only for exactly that shape — `blocked` with
   no `merge` outcome recorded — since a run magi did land through its own
   loop already has its own record of what happened. */
function renderRunFoldMerged(run) {
  const box = $("run-fold-merged-box");
  if (!box) return;
  clear(box);

  const status = String(run.status || "");
  if (status !== "blocked" || run.merge) return;

  if (armedFoldMerged === run.id) {
    const input = el("input", {
      type: "text",
      placeholder: "https://github.com/owner/repo/pull/123",
    });
    const cancel = el("button", {
      class: "btn btn-quiet",
      type: "button",
      text: "Cancel",
      onclick: () => { armedFoldMerged = null; renderRunFoldMerged(run); },
    });
    const confirm = el("button", {
      class: "btn btn-quiet",
      type: "button",
      text: foldMergedBusy === run.id ? "Recording…" : "Record as merged",
      disabled: foldMergedBusy === run.id,
      onclick: () => foldMergedRun(run.id, input.value),
    });
    box.append(
      el("div", { class: "stakes-confirm" },
        el("p", { class: "card-note", text: "Paste the pull request the operator merged by hand. This confirms it is actually merged, records the run as landed, and folds its worktrees." }),
        input,
        el("div", { class: "stakes-row" }, cancel, confirm),
      ),
    );
    requestAnimationFrame(() => input.focus({ preventScroll: true }));
  } else {
    box.append(
      el("div", { class: "stakes-confirm" },
        el("button", {
          class: "btn btn-quiet",
          type: "button",
          text: "Record as merged…",
          onclick: () => { armedFoldMerged = run.id; renderRunFoldMerged(run); },
        }),
        el("p", { class: "card-note", text: "For when this run's branch was merged outside of magi — no pull request magi opened itself is recorded here." }),
      ),
    );
  }
}

async function foldMergedRun(id, prUrl) {
  const url = String(prUrl || "").trim();
  if (!url) {
    fail("Paste the pull request's URL first.");
    return;
  }
  foldMergedBusy = id;
  try {
    const out = await postJson(API.foldMergedRun(id), { pr_url: url });
    ok();
    announce(`Recorded ${shortId(id)} as merged via ${url}: ${out.before} → ${out.after}.`);
    armedFoldMerged = null;
    closeRunActions();
    cancelDetailSections(`run:${id}:`);
    if (state.detail.id === id) await loadRun(id);
  } catch (error) {
    closeRunActions();
    fail(`Could not record ${shortId(id)} as merged: ${error.message}`);
  } finally {
    foldMergedBusy = null;
  }
}

function renderRunDelete(run) {
  const box = $("run-delete-box");
  if (!box) return;
  clear(box);

  const reason = runDeleteReason(run);
  if (reason) {
    const disabledBtn = el("button", {
      class: "btn btn-quiet",
      type: "button",
      text: "Delete run\u2026",
      disabled: true,
    });
    box.append(
      el("div", { class: "stakes-confirm" },
        disabledBtn,
        el("p", { class: "card-note", text: reason }),
      ),
    );
    return;
  }

  const armed = armedRunDelete === run.id;
  if (!armed) armedRunDeleteFocused = null;
  if (armed) {
    const cancel = el("button", {
      class: "btn btn-quiet",
      type: "button",
      text: "Cancel",
      onclick: () => {
        armedRunDelete = null;
        renderRunDelete(run);
      },
    });
    const confirm = el("button", {
      class: "btn btn-quiet",
      type: "button",
      text: "Yes, delete run now",
      onclick: () => deleteRun(run.id),
    });
    box.append(
      el("div", { class: "stakes-confirm" },
        el("p", { class: "stakes-warn", text: "Deleting removes all recorded state and artifacts. This cannot be undone." }),
        el("div", { class: "stakes-row" },
          cancel,
          confirm,
        ),
      ),
    );
    if (armedRunDeleteFocused !== run.id) {
      armedRunDeleteFocused = run.id;
      requestAnimationFrame(() => cancel.focus({ preventScroll: true }));
    }
  } else {
    box.append(
      el("button", {
        class: "btn btn-quiet",
        type: "button",
        text: "Delete run\u2026",
        onclick: () => {
          armedRunDelete = run.id;
          renderRunDelete(run);
        },
      }),
    );
  }
}

async function deleteRun(id) {
  try {
    await deleteReq(API.deleteRun(id));
    ok();
    announce(`Run ${shortId(id)} removed.`);
    armedRunDelete = null;
    closeRunActions();
    location.hash = "#/runs";
  } catch (error) {
    armedRunDelete = null;
    closeRunActions();
    fail(`Could not delete run ${shortId(id)}: ${error.message}`);
  }
}

/* Every question this run has ever asked, open ones first: the answered ones
   are the record of the decisions that shaped the work below. They are
   answerable right here, so arriving from the runs list is not a detour. */
/* The first row of the run actions sheet: the way to the owning task, within
   thumb reach. It lives in its own box so it neither depends on the run being
   unfolded nor gets rebuilt by the fold confirmation. A plain link: the hash
   change does the navigating, and nothing here touches location. */
function renderRunTaskEntry(run) {
  const box = $("run-task-box");
  clear(box);
  const t = run.task;
  if (!t || !t.id) {
    box.append(
      el("button", { class: "btn sheet-task-link", type: "button", disabled: true, text: "Open task" }),
      el("p", { class: "card-note", text: "This run was started directly, no task." }),
    );
    return;
  }
  const label = ["Open task ", t.short || t.id];
  if (t.status) label.push(" ", chip(t.status, TASK_STATUS));
  box.append(el("a", {
    class: "btn sheet-task-link",
    href: `#/tasks/${encodeURIComponent(t.id)}`,
    onclick: () => closeRunActions(),
  }, ...label));
  const chatBtn = openChatLink(sourceLinkOf(t), "sheet-task-link");
  if (chatBtn) {
    chatBtn.addEventListener("click", () => closeRunActions());
    box.append(chatBtn);
  }
}

/* One line under a run's header about its task. It leads with "Task" and the
   task's own chip, so it never reads as this run's status. */
function taskLine(run) {
  const line = $("run-task-line");
  const t = run.task;
  if (!t || !t.id) { show(line, false); return; }
  const runLink = (b) => el("a", { href: `#/runs/${encodeURIComponent(b.id)}`, text: b.short });
  const kids = [
    "Task ",
    el("a", { href: `#/tasks/${encodeURIComponent(t.id)}`, text: t.short }),
    ": ",
    chip(t.status, TASK_STATUS),
    " ",
  ];
  if (t.finished_by) {
    kids.push("via run ", runLink(t.finished_by), ` (${t.finished_by.outcome})`);
  } else if (t.closed_by_hand) {
    kids.push("closed by hand");
  } else if (!t.is_latest && t.latest) {
    if (t.status === "queued" || t.status === "running") {
      kids.push("re-queued, a newer run ", runLink(t.latest), ` is ${t.latest.status || "unreadable"}`);
    } else {
      kids.push("superseded by run ", runLink(t.latest), ` (${t.latest.outcome})`);
    }
  } else if (t.status === "held") {
    kids.push(`this run was the last attempt (${t.attempts}/${t.max_attempts})`);
  } else if (t.status === "queued" || t.status === "running") {
    kids.push(`attempt ${t.attempts}/${t.max_attempts}`);
  }
  kids.push(" \u00b7 ", el("a", { class: "task-chip-link", href: `#/tasks/${encodeURIComponent(t.id)}`, text: "all attempts" }));
  const chatBtn = openChatLink(sourceLinkOf(t));
  if (chatBtn) kids.push(" \u00b7 ", chatBtn);
  line.replaceChildren(...kids);
  show(line, true);
}

function renderAsks(run) {
  const mine = (state.questions || []).filter((q) => q.run === run.id);
  show($("run-ask-panel"), mine.length > 0);
  if (mine.length === 0) return;

  const open = mine.filter((q) => q.status === "open").length;
  setText($("run-ask-title"), open > 0 ? "Waiting on you" : "Decisions");
  setText($("run-ask-count"), open > 0 ? `${open} open` : plural(mine.length, "on record", "on record"));
  syncList($("run-asks"), sortQuestions(mine), (q) => q.id, createAskCard,
    (row, q) => updateAskCard(row, q, { compact: true }));
}

/* What the land panel paints for `raw`, the run's recorded pull request.
   `run.status` wins over a stale record: a merged run is a merged PR, and a
   finished run (superseded, blocked, ...) that still records "open" is only
   "last seen open" - the record froze when the run stopped polling, and
   another run may have landed the PR since. Never painted as landing. */
function landView(run, raw) {
  if (run.status === "merged" && raw.state !== "merged") return { ...raw, state: "merged" };
  if (run.done && raw.state === "open") return { ...raw, stale: true };
  return raw;
}

function renderLand(run) {
  const raw = landOf(run);
  show($("run-land-panel"), Boolean(raw));
  if (!raw) return;

  // The run's own status is written the moment the land loop decides the
  // outcome, but a merge magi performs itself can leave `pr.state` at the
  // last polled value until observe() runs again - see land.rs's
  // Step::Merge, and a run recorded before that was fixed stays stale on
  // disk forever. `run.status` is the more authoritative field once it
  // says merged, so the panel defers to it rather than repainting a
  // finished run as still landing.
  const pr = landView(run, raw);

  const box = $("run-land");
  clear(box);
  // Same reasoning as the card link: an untrusted scheme is rendered as plain
  // text rather than as something tappable.
  const prHref = forgeUrl(pr.url);
  /* append() drops null / undefined / false / "" children; the native
     Node.append would print the literal text "null" for a rail or a
     follow-up list that has nothing to show. */
  append(box, [
    el("div", { class: "land-top" },
      prHref
        ? el("a", {
            class: "pr-link", href: prHref, title: prHref,
            target: "_blank", rel: "noopener noreferrer",
            text: `PR #${pr.number}`,
          })
        : el("span", { class: "ask-seat", text: `PR #${pr.number}` }),
      el("span", { class: "tag", "data-tone": PR_TONE[pr.state] || "ink", text: pr.stale ? "last seen open" : pr.state || "unknown" }),
      pr.stale ? null : checksChip(pr),
    ),
    landRoundNote(pr) ? el("p", { class: "land-note", text: landRoundNote(pr) }) : null,
    roundRail(pr),
    el("p", { class: "land-note", text: landNote(pr) }),
    followupList(run),
  ]);
}

/* Tasks filed from the findings this run's merge left open. */
function followupList(run) {
  const items = Array.isArray(run.followups) ? run.followups : [];
  if (!items.length) return null;
  return el("p", { class: "land-note" },
    "Follow-up tasks: ",
    ...items.flatMap((f, i) => [
      i ? ", " : "",
      el("a", {
        href: `#/tasks/${encodeURIComponent(f.task)}`,
        title: (f.findings || []).join(", "),
        text: `${f.task.split("-").pop()} (${(f.findings || []).join(", ")})`,
      }),
    ]),
  );
}

function firstLine(text) {
  if (typeof text !== "string") return "";
  for (const line of text.split("\n")) {
    const trimmed = line.trim();
    if (trimmed) return trimmed.length > 96 ? `${trimmed.slice(0, 95)}\u2026` : trimmed;
  }
  return "";
}

/* `advise::Reflection` on the wire: "strong" | "faint" | "absent". Not the
   three-colour vote/severity scale reused elsewhere — this is about how
   much of a proposal survived into the synthesis, not a verdict on it, so
   "absent" (the seat produced no proposal at all) gets the same rust as a
   failure elsewhere, but "faint" reads as a quieter gold than a reviewer's
   finding does. */
function reflectionTone(reflection) {
  switch (reflection) {
    case "strong": return "teal";
    case "faint": return "gold";
    case "absent": return "rust";
    default: return null;
  }
}

function reflectionLabel(reflection) {
  switch (reflection) {
    case "strong": return "reflected in the brief";
    case "faint": return "barely reflected";
    case "absent": return "no proposal";
    default: return String(reflection || "");
  }
}

/* The design-deliberation stage as one slim row: a chip per advisor seat
   (tone dot, seat, agent, and how much of its proposal survived, in words as
   well as colour), a hairline running to a "brief" marker. The marker is
   filled when a synthesis exists and hollow when none came of it. */
function adviseStrip(records, hasSynthesis) {
  const nodes = [];
  records.forEach((record, i) => {
    const reflection = record.reflection || "absent";
    nodes.push(el("span", {
      class: "advise-chip",
      role: "listitem",
      "data-reflection": reflection,
      style: `--chip-tone: ${candTone(i)}`,
      title: `${record.seat || "?"}${record.agent ? ` (${record.agent})` : ""}: ${reflectionLabel(reflection)}`,
    },
      el("span", { class: "advise-dot", "aria-hidden": "true" }),
      el("span", { class: "advise-seat", text: record.seat || "?" }),
      el("span", { class: "advise-agent", text: record.agent || "" }),
      el("span", { class: "advise-reflect", text: reflectionLabel(reflection) }),
    ));
  });
  nodes.push(
    el("span", { class: "advise-link", "aria-hidden": "true" }),
    el("span", {
      class: "advise-brief",
      role: "listitem",
      "data-state": hasSynthesis ? "filled" : "empty",
      text: hasSynthesis ? "brief" : "no brief",
    }),
  );
  return nodes;
}

function renderAdvise(run) {
  const advice = run.advice;
  const records = advice && Array.isArray(advice.records) ? advice.records : [];
  show($("run-advise-panel"), records.length > 0);
  if (records.length === 0) return;

  const proposed = records.filter((r) => r.proposal).length;
  setText($("advise-count"), `${proposed} of ${plural(records.length, "advisor", "advisors")} proposed`);

  const strip = $("advise-strip");
  clear(strip);
  append(strip, adviseStrip(records, Boolean(advice.synthesis)));
  setText($("advise-proposals-count"), plural(records.length, "seat", "seats"));

  const synthesisEl = $("advise-synthesis");
  show(synthesisEl, Boolean(advice.synthesis));
  renderMd(synthesisEl, run.advice_md ? run.advice_md.synthesis : []);

  const list = $("run-advisors");
  clear(list);
  records.forEach((record, i) => {
    list.append(el("li", { class: "cand", style: `--cand-tone: ${candTone(i)}` },
      el("div", { class: "cand-head" },
        el("span", { class: "cand-label", text: record.seat || "?" }),
        el("span", { class: "cand-agent", text: record.agent || "" }),
        el("span", {
          class: "tag",
          "data-tone": reflectionTone(record.reflection),
          text: reflectionLabel(record.reflection),
        }),
      ),
      record.proposal
        ? mdBlock("cand-summary", run.advice_md && run.advice_md.approaches ? run.advice_md.approaches[i] : [])
        : el("p", { class: "card-note", text: record.error || "No proposal." }),
    ));
  });
}

/* The verdict of a one-candidate run in the design-deliberation shape: one
   chip for the candidate and a "solo" marker where that panel shows "brief". */
function renderVerdictSolo(candidate) {
  const label = candidate.label || "?";
  const dead = !viable(candidate);
  const strip = $("verdict-solo");
  setText($("verdict-solo-note"),
    `Only one candidate, so there is no judging or vote; ${label} goes straight to review.`);
  strip.setAttribute("aria-label", `Solo run, 1 candidate${dead ? ", not viable" : ""}`);
  const chip = el("span", {
    class: "advise-chip",
    role: "listitem",
    style: `--chip-tone: ${candTone(0)}`,
    title: `${label}${candidate.agent ? ` (${candidate.agent})` : ""}`,
  },
    el("span", { class: "advise-dot", "aria-hidden": "true" }),
    el("span", { class: "advise-seat", text: label }),
    el("span", { class: "advise-agent", text: candidate.agent || "" }),
  );
  if (dead) chip.setAttribute("data-dead", "");
  strip.append(
    chip,
    el("span", { class: "advise-link", "aria-hidden": "true" }),
    el("span", { class: "advise-brief", role: "listitem", "data-state": "filled", text: "solo" }),
  );
}

function renderVerdict(run) {
  const tally = run.tally;
  const panel = $("run-verdict");
  const candidates = Array.isArray(run.candidates) ? run.candidates : [];
  show(panel, Boolean(tally) || candidates.length > 0);
  if (!tally && candidates.length === 0) return;

  const converge = $("converge");
  clear(converge);
  /* A solo run has nothing to judge: the compact strip replaces the diagram.
     Decided on the candidate count alone, never on how many stayed viable. */
  const solo = candidates.length === 1;
  const soloStrip = $("verdict-solo");
  clear(soloStrip);
  setText($("verdict-count"), solo ? "solo · 1 candidate" : "");
  show($("verdict-solo-note"), solo);
  show(soloStrip, solo);
  if (solo) {
    clear($("verdict-stamp"));
    clear($("magi-seats"));
    clear($("tally-facts"));
    show($("verdict-stamp"), false);
    show($("magi-seats"), false);
    show($("tally-facts"), false);
    show(converge, false);
    renderVerdictSolo(candidates[0]);
    return;
  }
  show($("tally-facts"), true);
  show(converge, true);
  /* A winner label alone does not mean a verdict. A run whose panel collapsed
     still records the one ranking it got, so the diamond is only drawn as
     decided when the quorum backs it. */
  const decided = Boolean(tally && tally.met_quorum);
  renderVerdictStamp(run, tally, decided);
  renderMagiSeats(run, tally);
  converge.append(convergeDiagram(candidates, tally ? tally.winner : null, decided));

  const facts = $("tally-facts");
  clear(facts);
  if (!tally) {
    facts.append(
      el("dt", { text: "Verdict" }),
      el("dd", { text: "Not reached yet." }),
    );
    return;
  }

  const first = tally.first_choice || {};
  const votes = Object.keys(first)
    .sort()
    .map((label) => `${label}: ${first[label]}`)
    .join("  \u00b7  ");

  const rows = [
    ["Winner", tally.winner
      ? `Candidate ${tally.winner}${decided ? "" : " \u2014 provisional only"}`
      : "\u2014"],
  ];
  /* `uncontested` means no panel was asked \u2014 a single viable candidate, or
     a review-only run. The panel/quorum/agreement rows below all describe a
     panel that sat, so showing them here (0 of 0 present, "still split" with
     nothing to split) would read as the same collapse a real stall produces. */
  if (tally.uncontested) {
    rows.push(["Judging", `Not needed \u2014 ${tally.uncontested}`]);
  } else {
    rows.push(
      ["First choices", votes || "\u2014"],
      ["Panel", `${Number(tally.present) || 0} of ${Number(tally.judges) || 0} present, quorum ${Number(tally.quorum) || 0}`],
      /* Quorum is the field that says whether the verdict is worth anything. */
      ["Quorum", tally.met_quorum ? "Met" : "NOT MET \u2014 the verdict is not trustworthy"],
      ["Agreement", tally.unanimous_final
        ? "Unanimous final vote"
        : `Split; ${plural(Number(tally.changed_votes) || 0, "judge", "judges")} moved`],
      ["Deliberated", tally.deliberated ? "Yes" : "No"],
    );
    if (tally.tie_break) rows.push(["Tie break", tally.tie_break]);
  }

  for (const [term, value] of rows) {
    facts.append(el("dt", { text: term }), el("dd", { text: value }));
  }
}

/* The verdict as an Eva-style stamp. 承認 appears only when the quorum backs a
   winner (`decided`, i.e. tally.met_quorum). A winner without a quorum is a
   dashed, faded 暫定 / PROVISIONAL stamp, and a stalled run gets no stamp at
   all: it must never look decided. The English words stay in the DOM. */
function renderVerdictStamp(run, tally, decided) {
  const box = $("verdict-stamp");
  clear(box);
  const winner = tally ? tally.winner : null;
  const stalled = displayedRunStatus(run) === "stalled" || run.status === "stalled";
  /* The quorum approves a candidate *selection*, not the change. A review-only
     or uncontested run carries a winner and met_quorum before any review
     happens, and its review may then reject: no approval stamp unless a panel
     actually sat (not uncontested) and the last review round did not reject. */
  const rounds = Array.isArray(run.reviews) ? run.reviews : [];
  const lastRound = rounds.length ? rounds[rounds.length - 1] : null;
  const reviewRejected = Boolean(lastRound && lastRound.verdict === "reject");
  if (!winner || stalled || (decided && (tally.uncontested || reviewRejected))) {
    show(box, false);
    return;
  }
  if (decided) {
    box.append(el("span", { class: "stamp stamp-approved", lang: "ja", "aria-label": `Approved: candidate ${winner}` },
      el("span", { class: "stamp-ja", text: "\u627f\u8a8d" }),
      el("span", { class: "stamp-en", lang: "en", text: `Candidate ${winner}` })));
  } else {
    box.append(el("span", { class: "stamp stamp-provisional", lang: "ja", "aria-label": `Provisional: candidate ${winner} leads, no quorum` },
      el("span", { class: "stamp-ja", text: "\u66ab\u5b9a" }),
      el("span", { class: "stamp-en", lang: "en", text: "PROVISIONAL" })));
  }
  show(box, true);
}

/* One panel per judge seat, MAGI style. Only what the run record already says
   about a seat is shown: mid-answer (`run.active`) or out of quota
   (`run.quota`). A seat in neither is not claimed to be present or to have
   approved anything; the present count and quorum stay in the Panel row. */
const MAGI_NAMES = ["MELCHIOR-1", "BALTHASAR-2", "CASPER-3"];

function renderMagiSeats(run, tally) {
  const box = $("magi-seats");
  const judges = tally && !tally.uncontested ? Math.max(Number(tally.judges) || 0, 0) : 0;
  if (judges === 0) {
    clear(box);
    show(box, false);
    return;
  }
  const active = run.active && typeof run.active === "object" ? run.active : {};
  const quota = new Set((Array.isArray(run.quota) ? run.quota : []).map((q) => q && q.seat));
  clear(box);
  for (let n = 1; n <= judges; n += 1) {
    const seat = `judge-${n}`;
    const state = quota.has(seat) ? "quota" : seat in active ? "active" : "none";
    const note = state === "quota" ? "\u6b20\u5e2d \u00b7 QUOTA" : state === "active" ? "\u5be9\u8b70\u4e2d \u00b7 deliberating" : "";
    box.append(el("div", { class: "magi-seat", "data-state": state, "data-seat": seat },
      el("span", { class: "magi-name", text: n <= MAGI_NAMES.length ? MAGI_NAMES[n - 1] : `JUDGE-${n}` }),
      el("span", { class: "magi-id", text: seat }),
      el("span", { class: "magi-state", lang: "ja", text: note })));
  }
  show(box, true);
}

/* The mark, drawn from the real candidate list: independent bodies at the top,
   one gold verdict at the convergence point. The winner's stroke survives at
   full weight; the others recede, and a candidate that never produced work is
   dashed. `decided` is the quorum: without it the convergence point stays
   hollow, because a stalled run reached no verdict however its ranking read. */
function convergeDiagramSingle(candidates, winner, decided) {
  const width = 320;
  const height = 132;
  const midX = width / 2;
  const knot = 96;
  const count = Math.max(candidates.length, 1);

  const labels = candidates.map((c) => c.label).filter(Boolean).join(", ");
  const root = svg("svg", {
    viewBox: `0 0 ${width} ${height}`,
    role: "img",
    "aria-label": candidates.length
      ? `${plural(candidates.length, "candidate", "candidates")} ${labels}${winner && decided ? `; ${winner} won` : winner ? `; ${winner} leads but the panel reached no quorum` : "; no verdict yet"}`
      : "No candidates yet",
  });

  const span = Math.min(96, (width - 68) / Math.max(count - 1, 1));
  const xs = candidates.map((_, i) => midX + (i - (count - 1) / 2) * span);

  candidates.forEach((candidate, i) => {
    const x = xs[i];
    const won = winner && candidate.label === winner && decided;
    const dead = !viable(candidate);
    const tone = candTone(i);
    const path = x === midX
      ? `M ${x} 44 L ${x} ${knot}`
      : `M ${x} 44 C ${x} ${knot - 22}, ${(x + midX) / 2} ${knot - 8}, ${midX} ${knot}`;

    root.append(svg("path", {
      d: path,
      fill: "none",
      stroke: tone,
      "stroke-width": won ? 5 : 2.5,
      "stroke-linecap": "round",
      "stroke-dasharray": dead ? "3 5" : null,
      opacity: won ? 1 : dead ? 0.35 : 0.55,
    }));
    root.append(svg("circle", {
      cx: x, cy: 26, r: 13,
      fill: dead ? "var(--sunk)" : tone,
      stroke: tone,
      "stroke-width": 2,
      "stroke-dasharray": dead ? "3 3" : null,
    }));
    root.append(svg("text", {
      x, y: 31,
      "text-anchor": "middle",
      fill: dead ? tone : "var(--surface)",
      text: candidate.label || "?",
    }));
  });

  if (winner && decided) {
    root.append(svg("rect", {
      x: midX - 11, y: knot - 11, width: 22, height: 22,
      transform: `rotate(45 ${midX} ${knot})`,
      fill: "var(--gold-line)",
    }));
    root.append(svg("path", {
      d: `M ${midX} ${knot + 16} L ${midX} ${height - 8}`,
      stroke: "var(--gold-line)", "stroke-width": 5, "stroke-linecap": "round",
    }));
  } else {
    /* No verdict: the convergence point is drawn hollow, so an unfinished or
       collapsed run does not display a decided diamond. */
    root.append(svg("rect", {
      x: midX - 10, y: knot - 10, width: 20, height: 20,
      transform: `rotate(45 ${midX} ${knot})`,
      fill: "none", stroke: "var(--line-2)", "stroke-width": 2, "stroke-dasharray": "3 3",
    }));
  }

  return root;
}

/* The mark, drawn from the real candidate list in the MAGI panel idiom:
   hexagonal candidate nodes at the top, angular wiring, one hexagonal verdict
   node at the convergence point and a chamfered plate naming its state. The
   winner's stroke survives at full weight; the others recede, and a candidate
   that never produced work is dashed. `decided` is the quorum: without it the
   convergence node is never filled, because a stalled run reached no verdict
   however its ranking read. */
function convergeDiagram(candidates, winner, decided) {
  /* The MAGI-panel drawing is for a competition only; a single candidate
     keeps its original drawing. */
  if (candidates.length < 2) return convergeDiagramSingle(candidates, winner, decided);
  const width = 320;
  const height = 160;
  const midX = width / 2;
  const knot = 96;
  const count = Math.max(candidates.length, 1);

  const labels = candidates.map((c) => c.label).filter(Boolean).join(", ");
  const root = svg("svg", {
    class: "cv-duel",
    viewBox: `0 0 ${width} ${height}`,
    role: "img",
    "aria-label": candidates.length
      ? `${plural(candidates.length, "candidate", "candidates")} ${labels}${winner && decided ? `; ${winner} won` : winner ? `; ${winner} leads but the panel reached no quorum` : "; no verdict yet"}`
      : "No candidates yet",
  });

  /* flat-top hexagon around (cx, cy) with circumradius r */
  const hex = (cx, cy, r) => {
    const h = r * 0.866;
    return [[cx - r, cy], [cx - r / 2, cy - h], [cx + r / 2, cy - h],
      [cx + r, cy], [cx + r / 2, cy + h], [cx - r / 2, cy + h]]
      .map(([px, py]) => `${px.toFixed(1)},${py.toFixed(1)}`).join(" ");
  };

  /* Fills for the states that have no verdict. The ids are namespaced so they
     cannot collide with any other document-level pattern. */
  const hatch = (id, color) => svg("pattern", {
    id, width: 6, height: 6, patternUnits: "userSpaceOnUse", patternTransform: "rotate(45)",
  }, svg("rect", { width: 6, height: 6, fill: "var(--sunk)" }),
    svg("rect", { width: 2, height: 6, fill: color }));
  root.append(svg("defs", null,
    hatch("verdict-hatch", "var(--hatch)"),
    hatch("verdict-hatch-gold", "var(--hatch-gold)")));

  const span = Math.min(96, (width - 68) / Math.max(count - 1, 1));
  const xs = candidates.map((_, i) => midX + (i - (count - 1) / 2) * span);

  candidates.forEach((candidate, i) => {
    const x = xs[i];
    const won = winner && candidate.label === winner && decided;
    const dead = !viable(candidate);
    const tone = candTone(i);
    const path = x === midX
      ? `M ${x} 40 L ${x} ${knot - 15}`
      : `M ${x} 40 L ${x} 52 L ${midX} ${knot - 15}`;

    root.append(svg("path", {
      d: path,
      fill: "none",
      stroke: tone,
      "stroke-width": won ? 3 : 1.5,
      "stroke-linejoin": "miter",
      "stroke-dasharray": dead ? "3 4" : null,
      opacity: won ? 1 : dead ? 0.35 : 0.55,
    }));
    root.append(svg("polygon", {
      points: hex(x, 26, 14),
      fill: dead ? "var(--sunk)" : tone,
      stroke: tone,
      "stroke-width": 1.5,
      "stroke-dasharray": dead ? "3 3" : null,
    }));
    root.append(svg("text", {
      class: "cv-label",
      x, y: 31,
      "text-anchor": "middle",
      fill: dead ? tone : "var(--surface)",
      text: (candidate.label || "?").toUpperCase(),
    }));
  });

  const known = Boolean(winner);
  if (known && decided) {
    root.append(svg("polygon", {
      points: hex(midX, knot, 15), fill: "var(--gold-line)", stroke: "var(--gold-line)", "stroke-width": 1.5,
    }));
    root.append(svg("text", {
      class: "cv-label", x: midX, y: knot + 5, "text-anchor": "middle",
      fill: "var(--surface)", text: String(winner).toUpperCase(),
    }));
  } else {
    /* No verdict: the node is dashed and hatched, never solid, so an
       unfinished or collapsed run does not display a decided verdict. */
    root.append(svg("polygon", {
      points: hex(midX, knot, 15),
      fill: known ? "url(#verdict-hatch-gold)" : "url(#verdict-hatch)",
      stroke: known ? "var(--gold-line)" : "var(--line-2)",
      "stroke-width": 1.5, "stroke-dasharray": "3 3",
    }));
  }

  const word = known && decided ? `SELECTED · ${String(winner).toUpperCase()}`
    : known ? `PROVISIONAL · ${String(winner).toUpperCase()}` : "PENDING";
  const plateW = 200;
  const px = midX - plateW / 2;
  const py = 122;
  const ph = 26;
  const c = 7;
  root.append(svg("polygon", {
    class: "cv-plate-frame",
    points: `${px + c},${py} ${px + plateW - c},${py} ${px + plateW},${py + c} ${px + plateW},${py + ph - c} ${px + plateW - c},${py + ph} ${px + c},${py + ph} ${px},${py + ph - c} ${px},${py + c}`,
    fill: "var(--sunk)",
    stroke: known && decided ? "var(--gold-line)" : "var(--line-2)",
    "stroke-width": 1.5,
    "stroke-dasharray": known && decided ? null : "4 3",
  }));
  root.append(svg("text", {
    class: "cv-plate", x: midX, y: py + 17, "text-anchor": "middle",
    fill: known && decided ? "var(--gold-line)" : "var(--ink-3)", text: word,
  }));

  return root;
}

function renderCandidates(run) {
  const candidates = Array.isArray(run.candidates) ? run.candidates : [];
  const historical = run.progress?.review_only === true;
  setText($("cand-title"), historical ? "Reviewed candidate records" : "Candidates");
  show($("cand-history-note"), historical);
  show($("run-cands-panel"), candidates.length > 0);
  if (candidates.length === 0) return;

  const winner = run.tally ? run.tally.winner : null;
  const decided = Boolean(run.tally && run.tally.met_quorum);
  setText($("cand-count"), `${candidates.filter(viable).length} viable of ${candidates.length}`);

  const rounds = Array.isArray(run.reviews) ? run.reviews : [];
  const gate = Array.isArray(run.gate) ? run.gate : [];
  const target = reviewTarget(run);

  /* Cards are reconciled by run and label, never rebuilt wholesale: the
     reviews disclosure inside a card keeps its element, so the 5 s refresh
     cannot drop the focus, scroll position or open state of one the operator
     is reading. Only a part whose own data changed is rewritten. */
  const items = candidates.map((candidate, i) => ({ candidate, i }));
  syncList($("run-cands"), items, ({ candidate }) => `${run.id}:${candidate.label || "?"}`,
    () => {
      const body = el("div", { class: "cand-body" });
      const slot = el("div", { class: "cand-reviews-slot" });
      const card = el("li", { class: "cand" }, body, slot);
      card.refs = { body, slot };
      return card;
    },
    (card, { candidate, i }) => {
      const label = candidate.label || "?";
      const r = card.refs;
      setAttr(card, "data-winner", winner && candidate.label === winner && decided ? "1" : null);
      setAttr(card, "style", `--cand-tone: ${candTone(i)}`);

      const summaryMd = Array.isArray(run.candidate_summaries_md) ? run.candidate_summaries_md[i] : [];
      const bodySig = JSON.stringify([candidate, winner, decided, summaryMd]);
      if (r.body.dataset.sig !== bodySig) {
        r.body.dataset.sig = bodySig;
        clear(r.body);
        append(r.body, candidateBody(candidate, winner, decided, summaryMd));
      }

      const mine = label === target && (rounds.length > 0 || gate.length > 0);
      if (!mine) {
        clear(r.slot);
        delete r.slot.dataset.sig;
        r.reviews = null;
        return;
      }
      if (!r.reviews) {
        r.reviews = candidateReviews(run.id, label);
        r.slot.append(r.reviews.details);
      }
      const passed = reviewPassed(run);
      const reviewSig = JSON.stringify([rounds, gate, run.reviews_md, displayedRunStatus(run), passed]);
      if (r.slot.dataset.sig !== reviewSig) {
        r.slot.dataset.sig = reviewSig;
        r.slot.querySelector(".review-stamp-row")?.remove();
        if (passed) r.slot.prepend(reviewStamp());
        setText(r.reviews.count, reviewGist(rounds, gate));
        clear(r.reviews.list);
        r.reviews.list.append(...buildReviewRounds(rounds, gate, run.reviews_md));
      }
    });
}

function candidateBody(candidate, winner, decided, summaryMd) {
  const dead = !viable(candidate);
  const facts = [];
  if (candidate.commits) facts.push(plural(candidate.commits, "commit", "commits"));
  if (candidate.files) facts.push(plural(candidate.files, "file", "files"));
  const took = seconds(candidate.duration_ms);
  if (took) facts.push(took);
  if (candidate.branch) facts.push(candidate.branch);
  return [
    el("div", { class: "cand-head" },
      el("span", { class: "cand-label", text: candidate.label || "?" }),
      el("span", { class: "cand-agent", text: candidate.agent || "" }),
      winner && candidate.label === winner
        ? el("span", {
            class: "crown",
            "data-provisional": decided ? null : "1",
            text: decided ? "winner" : "provisional",
          })
        : null,
    ),
    facts.length ? numbers(facts) : null,
    dead
      ? el("p", {
          class: "card-note",
          text: candidate.failed
            || (candidate.verified_noop ? `Agent-verified no-op: ${candidate.verified_noop}` : "Produced no change at all."),
        })
      : null,
    candidate.summary ? mdBlock("cand-summary", summaryMd) : null,
    candidate.stat ? el("pre", { class: "stat", text: candidate.stat }) : null,
  ];
}

/* A candidate's reviews, folded by default. The open state is remembered per
   run and label; it is written from this element's own toggle, which knows
   its run, so a late event cannot file it under a different run. */
function candidateReviews(runId, label) {
  const key = `rev:${label}`;
  const count = el("span", { class: "count" });
  const list = el("ol", { class: "rounds" });
  const details = el("details", { class: "advanced cand-reviews" },
    el("summary", {}, "Reviews ", count), list);
  details.open = runPanelOpen(runId, key);
  details.addEventListener("toggle", () => setRunPanelOpen(runId, key, details.open));
  return { details, count, list };
}

/* `ReviewVote` on the wire: "approve" | "approve_with_findings" | "reject".
   Same three-colour scale a finding's severity gets, since a vote is exactly
   that kind of verdict — none, some, or stop. */
function voteTone(vote) {
  switch (vote) {
    case "approve": return "teal";
    case "approve_with_findings": return "gold";
    case "reject": return "rust";
    default: return null;
  }
}

/* A review vote as a tag. A `reject` vote carries the 否決 stamp and a plain
   `approve` the 承認 stamp; nothing else (a failed or blocked run included) is
   ever read as either. `approve_with_findings` keeps its own gold tone and no
   stamp, so it stays distinguishable from a plain approve. The English label
   stays in the DOM beside the stamp. */
function voteTag(vote, prefix) {
  const tag = el("span", { class: "tag", "data-tone": voteTone(vote), text: `${prefix || ""}${voteLabel(vote)}` });
  if (vote === "reject") {
    tag.append(" ", el("span", { class: "stamp-ja", lang: "ja", "aria-label": "rejected", text: "\u5426\u6c7a" }));
  } else if (vote === "approve") {
    tag.append(" ", el("span", { class: "stamp-ja", lang: "ja", "aria-label": "approved", text: "\u627f\u8a8d" }));
  }
  return tag;
}

/* The review passed completely: the last round's verdict is a plain approve,
   every reviewer (and every revote) approved without a finding, and the round
   is clean with nothing blocking. Anything missing, failed or stalled is
   false. Separate from the candidate-selection stamp. */
function reviewPassed(run) {
  const rounds = Array.isArray(run.reviews) ? run.reviews : [];
  if (!rounds.length) return false;
  if (displayedRunStatus(run) === "stalled" || run.status === "stalled") return false;
  const last = rounds[rounds.length - 1];
  if (!last || last.verdict !== "approve" || last.clean !== true || Number(last.blocking) !== 0) return false;
  const records = Array.isArray(last.reviews) ? last.reviews : [];
  if (!records.length) return false;
  if (Number(last.expected) > 0 && records.length < Number(last.expected)) return false;
  const plain = (rec) => rec && !rec.failed && rec.vote === "approve";
  if (!records.every((rec) => plain(rec) && !(Array.isArray(rec.findings) && rec.findings.length))) return false;
  const revotes = Array.isArray(last.reconsideration) ? last.reconsideration : [];
  return revotes.every(plain);
}

function reviewStamp() {
  return el("div", { class: "verdict-stamp-row review-stamp-row" },
    el("span", { class: "stamp stamp-approved", lang: "ja", "aria-label": "Review passed" },
      el("span", { class: "stamp-ja", text: "\u627f\u8a8d" }),
      el("span", { class: "stamp-en", lang: "en", text: "REVIEW PASSED" })));
}

function voteLabel(vote) {
  switch (vote) {
    case "approve": return "approve";
    case "approve_with_findings": return "approve w/ findings";
    case "reject": return "reject";
    default: return String(vote || "");
  }
}

/* The review rounds as DOM nodes, shared by the candidate card they belong to
   and the unattributed fallback panel. */
function buildReviewRounds(rounds, gate, roundsMd) {
  const nodes = [];
  const mdRounds = Array.isArray(roundsMd) ? roundsMd : [];
  for (const [roundIdx, round] of rounds.entries()) {
    const roundMd = mdRounds[roundIdx] || {};
    const reviewersMd = roundMd.reviewers || [];
    const blocking = Number(round.blocking) || 0;
    const records = Array.isArray(round.reviews) ? round.reviews : [];

    const node = el("li", { class: "round" },
      el("div", { class: "round-head" },
        el("span", { class: "round-n", text: `Round ${round.round}` }),
        round.clean
          ? el("span", { class: "tag", "data-tone": "teal", text: "clean" })
          : el("span", { class: "tag", "data-tone": "rust", text: `${plural(blocking, "blocker", "blockers")}` }),
        round.verify_retried
          ? el("span", { class: "tag", "data-tone": "gold", text: "verify retried" })
          : null,
        round.e2e_deferred
          ? el("span", { class: "tag", "data-tone": "gold", text: "e2e deferred" })
          : null,
        Array.isArray(round.e2e) && round.e2e.some((o) => o && o.resource_blocked)
          ? el("span", { class: "tag", "data-tone": "gold", text: "e2e could not run (resource unavailable)" })
          : null,
        round.verdict
          ? voteTag(round.verdict, "verdict: ")
          : null,
        round.vote_split
          ? el("span", { class: "tag", "data-tone": "gold", text: "votes split" })
          : null,
        round.head ? el("span", { class: "head-sha", title: "reviewed HEAD", text: String(round.head).slice(0, 7) }) : null,
        round.verified_head
          ? el("span", { class: "head-sha", title: "verified HEAD", text: `verified ${String(round.verified_head).slice(0, 7)}` })
          : null,
        // Fresh means the exact commit reviewers are looking at was itself
        // checked; a round that checked an earlier commit is a reference,
        // not proof about this one - never shown the same way.
        round.verified_head && round.verified_head !== round.head
          ? el("span", { class: "tag", "data-tone": "gold", text: "verified an earlier head" })
          : null,
        round.verified_at
          ? el("span", { class: "head-sha", title: "when the verification ran", text: String(round.verified_at) })
          : null,
      ),
    );

    for (const [recIdx, record] of records.entries()) {
      const recMd = reviewersMd[recIdx] || {};
      const findings = Array.isArray(record.findings) ? record.findings : [];
      /* Pair each finding with its markdown before the severity sort: the
         server's array follows the recorded order, not the display order. */
      const paired = findings.map((f, k) => ({ f, md: (recMd.findings || [])[k] }));
      node.append(el("div", { class: "reviewer" },
        el("p", {},
          el("span", { class: "reviewer-name", text: `reviewer ${record.reviewer} \u00b7 ${record.agent || ""}` }),
          record.vote
            ? voteTag(record.vote)
            : null,
        ),
        record.failed ? el("p", { class: "card-note", text: record.failed }) : null,
        record.summary ? mdBlock("cand-summary", recMd.summary) : null,
        findings.length ? el("div", { class: "findings" }, paired
          .sort((a, b) => (SEV_RANK[b.f.severity] || 0) - (SEV_RANK[a.f.severity] || 0))
          .map(({ f: finding, md: detailMd }) => el("div", { class: "finding", "data-sev": finding.severity },
            el("div", { class: "finding-top" },
              el("span", { class: "finding-sev", text: finding.severity || "" }),
              el("span", { class: "finding-title", text: finding.title || "" }),
              finding.id ? el("span", { class: "finding-id", text: finding.id }) : null,
            ),
            finding.file
              ? el("p", { class: "finding-where", text: `${finding.file}${finding.line ? `:${finding.line}` : ""}` })
              : null,
            finding.detail ? mdBlock("finding-detail", detailMd) : null,
          ))) : null,
      ));
    }

    // Reconsideration only ever has entries when the round's initial votes
    // split \u2014 an empty array here means the panel already agreed, same as
    // an empty judge `deliberation`.
    const reconsideration = Array.isArray(round.reconsideration) ? round.reconsideration : [];
    if (reconsideration.length) {
      node.append(el("div", { class: "reviewer" },
        el("p", {}, el("span", { class: "reviewer-name", text: "reconsideration" })),
        el("div", { class: "findings" }, reconsideration.map((rv, rvIdx) =>
          el("div", { class: "finding" },
            el("div", { class: "finding-top" },
              el("span", { class: "finding-id", text: `reviewer ${rv.reviewer}` }),
              rv.vote
                ? voteTag(rv.vote)
                : el("span", { class: "tag", "data-tone": "rust", text: "no revote" }),
            ),
            rv.reason ? mdBlock("finding-detail", (roundMd.reconsideration || [])[rvIdx]) : null,
            rv.failed ? el("p", { class: "card-note", text: rv.failed }) : null,
          ))),
      ));
    }

    const e2e = Array.isArray(round.e2e) ? round.e2e : [];
    if (e2e.length) {
      node.append(commandList("Verification", e2e));
    } else if (round.e2e_deferred) {
      // Empty on purpose here, never "nothing to report": an empty `e2e`
      // also means "not configured" elsewhere, and the two must not look
      // the same — a deferred round has not passed and has not failed.
      node.append(el("p", { class: "card-note", text: round.e2e_defer_reason
        ? `Verification deferred to the fixer: ${round.e2e_defer_reason}`
        : "Verification deferred to the fixer" }));
    }

    if (round.fix) {
      const fix = round.fix;
      const fixMd = roundMd.fix || {};
      const addressed = Array.isArray(fix.addressed) ? fix.addressed : [];
      const rejected = Array.isArray(fix.rejected) ? fix.rejected : [];
      node.append(el("div", { class: "reviewer" },
        el("p", {}, el("span", { class: "reviewer-name", text: `fix \u00b7 ${fix.agent || ""}` })),
        // A lost adoption report is not "0 addressed / 0 declined": that
        // literal reads as every finding reviewed and rejected, when the
        // truth is magi never learned what the fixer did with them.
        fix.failed
          ? numbers([fix.committed ? "committed" : "no commit"])
          : numbers([
              `${addressed.length} addressed`,
              `${rejected.length} declined`,
              fix.committed ? "committed" : "no commit",
            ]),
        fix.failed ? el("p", { class: "card-note", text: `adoption report lost: ${fix.failed}` }) : null,
        fix.notes ? mdBlock("cand-summary", fixMd.notes) : null,
        rejected.length ? el("div", { class: "findings" }, rejected.map((r, rjIdx) =>
          el("div", { class: "finding" },
            el("div", { class: "finding-top" },
              el("span", { class: "finding-id", text: r.id || "" }),
              el("span", { class: "finding-title", text: "declined" }),
            ),
            r.why ? mdBlock("finding-detail", (fixMd.rejected || [])[rjIdx]) : null,
          ))) : null,
      ));
    }

    nodes.push(node);
  }

  if (gate.length) nodes.push(el("li", { class: "round" }, commandList("Gate", gate)));
  return nodes;
}

/* One line for a reviews summary. "open" is the last round's blocking count
   only: earlier rounds' blockers were fixed or carried into that round. */
function reviewGist(rounds, gate) {
  if (rounds.length === 0) return gate.length ? "gate only" : "";
  const last = rounds[rounds.length - 1];
  const blocking = Number(last.blocking) || 0;
  const tail = last.clean ? "clean" : blocking > 0 ? `${blocking} open` : "";
  return plural(rounds.length, "round", "rounds") + (tail ? `, ${tail}` : "");
}

/* Which candidate the run's reviews belong to: the winner, or the only
   candidate. Never several: copying them would make an unreviewed candidate
   look reviewed. Null means the record has no card to live in. */
function reviewTarget(run) {
  const candidates = Array.isArray(run.candidates) ? run.candidates : [];
  const winner = run.tally ? run.tally.winner : null;
  if (winner && candidates.some((c) => c.label === winner)) return winner;
  if (candidates.length === 1) return candidates[0].label || "?";
  return null;
}

function renderReviews(run) {
  /* On the wire this is Vec<ReviewRound>, each round holding the reviewers'
     records. This panel is only the fallback for a record no card can hold. */
  const rounds = Array.isArray(run.reviews) ? run.reviews : [];
  const gate = Array.isArray(run.gate) ? run.gate : [];
  const orphan = reviewTarget(run) === null && (rounds.length > 0 || gate.length > 0);
  show($("run-reviews-panel"), orphan);
  if (!orphan) return;

  setText($("review-count"), reviewGist(rounds, gate));

  const list = $("run-reviews");
  const passed = reviewPassed(run);
  const sig = JSON.stringify([run.id, rounds, gate, displayedRunStatus(run), passed]);
  if (list.dataset.sig === sig) return;
  list.dataset.sig = sig;
  const stampBox = $("review-stamp");
  clear(stampBox);
  if (passed) stampBox.append(...reviewStamp().childNodes);
  show(stampBox, passed);
  clear(list);
  list.append(...buildReviewRounds(rounds, gate, run.reviews_md));
}

function commandList(heading, commands) {
  return el("div", { class: "reviewer" },
    el("p", {}, el("span", { class: "reviewer-name", text: heading })),
    el("div", { class: "findings" }, commands.map((command) => {
      /* CommandOutcome::ok is a method; the wire has the exit code.
         resource_blocked means magi never got the command to run at all
         (shared build cache contention) - evidence about the machine, not
         about the patch, so it must never read the same as an actual fail. */
      const blocked = !!command.resource_blocked;
      const passed = !blocked && command.code === 0;
      const cmp = command.rerun_comparison;
      const cmpText = cmp && cmp.verdict
        ? `rerun comparison: ${cmp.verdict.kind}${cmp.first && cmp.first.artifact ? ` (attempt 1: ${cmp.first.artifact}` : ""}${cmp.second && cmp.second.artifact ? `${cmp.first && cmp.first.artifact ? ", " : " ("}attempt 2: ${cmp.second.artifact})` : cmp.first && cmp.first.artifact ? ")" : ""}`
        : null;
      return el("div", { class: "finding", "data-sev": blocked ? "major" : passed ? null : "blocker" },
        el("div", { class: "finding-top" },
          el("span", { class: "tag", "data-tone": blocked ? "gold" : passed ? "teal" : "rust", text: blocked ? "could not run" : passed ? "pass" : "fail" }),
          el("span", { class: "finding-where", text: command.command || "" }),
          command.artifact ? el("span", { class: "finding-id", text: command.artifact }) : null,
          blocked ? null : el("span", { class: "finding-id", text: command.code === null || command.code === undefined ? "timeout" : `exit ${command.code}` }),
        ),
        !passed && cmpText ? el("p", { class: "rmeta", text: cmpText }) : null,
        !passed && command.output_tail
          ? el("pre", { class: "stat", text: command.output_tail })
          : null,
      );
    })),
  );
}

/* Entries in `run.active` come in two shapes: a seat (blind — identifier
   only, never an agent id) and a running `verify.e2e` / `verify.gate` task
   (`task` set — no seat, no agent, just the command list's own name and,
   while a command is running, the command itself). `ActiveSeat::task` on the
   Rust side is the same tag this reads. */
function isTaskEntry(a) {
  return !!(a && a.task);
}

/* Seats and running verify/gate tasks still mid-answer, for the panel
   between "Landing" and "Verdict" — the same place in the column as the ask
   panel's reasoning: while something is still out, nothing below it that
   depends on the panel is going to change.

   `run.active` is keyed by seat (or by task name for a command-list task),
   and a seat entry carries no agent id on purpose: a judge or reviewer seat
   is blind, and the identifier alone ("judge-2", "review-1") is what the
   operator needs to answer "which seat is quiet" without this view becoming
   a second place that could leak who is behind it mid-run — see
   `ActiveSeat`'s Rust docs. `run.live` (`"live"` / `"dead"` / `"unknown"`,
   `run::Liveness`) says whether a process is actually still asking these
   seats anything right now, is provably not, or — no daemon claim and no
   pid this build could confirm either way — simply unknown; never folded
   into "dead" by guesswork. */
function renderActive(run) {
  const live = progressSnapshot(run).live;
  const active = run.active && typeof run.active === "object" ? run.active : {};
  const keys = Object.keys(active).sort();
  show($("run-active-panel"), keys.length > 0);
  if (keys.length === 0) return;

  setText($("run-active-label"), live === "live" && !run.done && !run.waiting && !run.parked && !run.resource_wait && !run.resource_block ? "Running now" : "Recorded activity");
  setText($("run-active-count"), String(keys.length));
  const note = $("run-active-note");
  const uncertain = live !== "live";
  show(note, uncertain);
  if (live === "dead") {
    setText(note, "No live daemon claims this run right now — likely left behind by a killed process, not a seat that is actually still working.");
  } else if (live === "unknown") {
    setText(note, "Whether a process is still driving this run could not be confirmed — this may still be genuinely running.");
  }

  const list = $("run-active");
  clear(list);
  const ended = run.done || live === "dead";
  const end = ended ? Date.parse(run.updated_at) : Date.now();
  for (const key of keys) {
    const a = active[key];
    const budget = Number(a.timeout_secs) || 0;
    const retry = Number(a.attempt) > 0 ? ` · retry ${a.attempt}` : "";
    const progress = isTaskEntry(a) && a.index && a.total ? ` (${a.index}/${a.total})` : "";
    list.append(el("li", {},
      el("span", { class: "seat", text: key }),
      el("span", { text: `${a.node || "?"}${retry}${progress}` }),
      el("span", {
        "data-seat-start": a.started_at || "", "data-seat-budget": String(budget),
        text: `${progressElapsed(a.started_at, end)} ${ended ? "at last record" : "elapsed"} · ${budget}s budget`,
      }),
      isTaskEntry(a) && a.command ? el("span", { class: "card-note", text: a.command }) : null,
    ));
  }
}

/* Clock ticks update text only, without rebuilding rows or fetching. */
function tickActive() {
  tickRunProgress();
  tickSeatClocks();
}

function renderQuota(run) {
  const losses = Array.isArray(run.quota) ? run.quota : [];
  show($("run-quota-panel"), losses.length > 0);
  if (losses.length === 0) return;

  setText($("run-quota-count"), plural(losses.length, "seat", "seats"));
  const list = $("run-quota");
  clear(list);
  for (const loss of losses) {
    list.append(el("li", {},
      el("span", { class: "seat", text: loss.seat || "" }),
      el("span", { text: `during ${loss.node || "?"}` }),
      el("span", { text: clock(loss.at) }),
      loss.reset ? el("span", { text: `resets ${loss.reset}` }) : null,
    ));
  }
}

/* One line per pass the run recorded. A run from before passes were kept has
   none, and its earlier passes stay unknown rather than guessed. */
function renderPasses(run) {
  const passes = Array.isArray(run.pass_views) ? run.pass_views : [];
  show($("run-passes-panel"), passes.length > 0);
  if (passes.length === 0) return;
  setText($("run-passes-count"), plural(passes.length, "pass", "passes"));
  const list = $("run-passes");
  clear(list);
  passes.forEach((p, i) => {
    const next = passes[i + 1];
    const how = p.resumed ? "resumed" : "started";
    const ended = p.end === "open" ? "in progress or finished" : p.label;
    list.append(el("li", {},
      el("span", { class: "seat", text: `#${p.index + 1}` }),
      el("span", { text: `${how} ${clock(p.started_at)}` }),
      linkify(el("span"), p.end === "open" ? ended : `stopped: ${ended}`),
      el("span", { text: next ? `continued by pass #${next.index + 1} at ${clock(next.started_at)}` : "" }),
    ));
  });
}

function renderHandovers(run) {
  const moves = Array.isArray(run.handovers) ? run.handovers : [];
  show($("run-handovers-panel"), moves.length > 0);
  if (moves.length === 0) return;

  setText($("run-handovers-count"), plural(moves.length, "seat", "seats"));
  const list = $("run-handovers");
  clear(list);
  for (const move of moves) {
    list.append(el("li", {},
      el("span", { class: "seat", text: move.seat || "" }),
      el("span", { text: `${move.from || "?"} \u2192 ${move.to || "?"}` }),
      linkify(el("span"), `during ${move.node || "?"}: ${move.reason || ""}`),
      el("span", { text: clock(move.at) }),
    ));
  }
}

/* "1m 05s", "2h 03m", "<1s": an elapsed span for the timeline. */
function spanText(ms) {
  if (!Number.isFinite(ms) || ms < 0) return "";
  const sec = Math.round(ms / 1000);
  if (sec < 1) return "<1s";
  if (sec < 60) return `${sec}s`;
  const min = Math.floor(sec / 60);
  if (min < 60) return `${min}m ${String(sec % 60).padStart(2, "0")}s`;
  return `${Math.floor(min / 60)}h ${String(min % 60).padStart(2, "0")}m`;
}

/* Consecutive events of one node become one group. The run record has no
   measured duration per node, so a group's span is "until the next group
   began" and is labelled as an estimate: parallel nodes interleave their
   events, and a measured figure would claim more than the record knows. */
function groupEvents(events) {
  const groups = [];
  for (const event of events) {
    const last = groups[groups.length - 1];
    if (last && last.node === (event.node || "")) last.events.push(event);
    else groups.push({ node: event.node || "", events: [event] });
  }
  groups.forEach((g, i) => {
    const start = Date.parse(g.events[0].at);
    const next = groups[i + 1] ? Date.parse(groups[i + 1].events[0].at) : NaN;
    g.span = Number.isNaN(start) || Number.isNaN(next) ? "" : spanText(next - start);
  });
  return groups;
}

function renderTimeline(run) {
  const events = Array.isArray(run.events) ? run.events : [];
  setText($("run-events-count"), events.length ? plural(events.length, "event", "events") : "");
  setText($("run-tab-timeline-count"), events.length ? String(events.length) : "");
  show($("run-events-empty"), events.length === 0);
  show($("run-events-note"), events.length > 0);

  const list = $("run-events");
  const signature = JSON.stringify([run.id, events]);
  if (list.dataset.signature === signature) return;
  list.dataset.signature = signature;
  clear(list);
  for (const group of groupEvents(events)) {
    list.append(el("li", { class: "tl-group" },
      el("div", { class: "tl-head" },
        el("span", { class: "tl-node", text: group.node || "\u2014" }),
        group.span ? el("span", { class: "tl-span", title: "Estimated: time until the next event", text: `~${group.span}` }) : null,
        group.events.length > 1 ? el("span", { class: "tl-n", text: `${group.events.length} events` }) : null,
      ),
      el("ul", { class: "tl-events" },
        ...group.events.map((event) => el("li", {},
          el("span", { class: "event-at", text: clock(event.at) }),
          linkify(el("span", { class: "event-msg" }), event.message || ""),
        )),
      ),
    ));
  }
}

/* ---- run detail tabs ----------------------------------------------------- *
 * The tab is part of the hash (#/runs/<id>/<tab>), so a deep link, back and
 * forward and a live refresh all agree without any stored state. Nothing that
 * loads data writes the hash. */
const RUN_TABS = ["overview", "timeline", "report"];

function applyRunTab() {
  const tab = state.route.name === "run" ? state.route.tab : "overview";
  const id = state.route.name === "run" ? state.route.id : "";
  for (const name of RUN_TABS) {
    const link = $(`run-tab-${name}`);
    setAttr(link, "aria-selected", name === tab ? "true" : "false");
    setAttr(link, "tabindex", name === tab ? null : "-1");
    const via = state.route.name === "run" && state.route.taskId
      ? `#/queue/${encodeURIComponent(state.route.taskId)}/runs/` : "#/runs/";
    setAttr(link, "href", `${via}${encodeURIComponent(id)}/${name}`);
    show($(`run-tabpanel-${name}`), name === tab);
  }
}

function wireRunTabs() {
  $("run-tabs").addEventListener("keydown", (event) => {
    const step = event.key === "ArrowRight" ? 1 : event.key === "ArrowLeft" ? -1 : 0;
    const home = event.key === "Home" ? 0 : event.key === "End" ? RUN_TABS.length - 1 : null;
    if (!step && home === null) return;
    event.preventDefault();
    const at = RUN_TABS.indexOf(state.route.tab);
    const next = home !== null ? home : (at + step + RUN_TABS.length) % RUN_TABS.length;
    const link = $(`run-tab-${RUN_TABS[next]}`);
    location.hash = link.getAttribute("href");
    link.focus();
  });
}

/* ---- loading ----------------------------------------------------------- */
/* One request per store. Notifications arriving during a read replace the
   pending target, never its applied revision. A skipped delta base forces a
   whole read, as do reconnects and the health fallback. */
const storeReads = new Map();
const storeRetryTimers = new Map();

function cancelStoreRetry(name) {
  clearTimeout(storeRetryTimers.get(name));
  storeRetryTimers.delete(name);
}

function renderStoreList(partial, render) {
  incrementalListRender = partial;
  try { render(); } finally { incrementalListRender = false; }
}

function mergeStore(name, rows, delta) {
  const merged = new Map((state[name] || []).map((row) => [row.id, row]));
  for (const id of delta.removed) merged.delete(id);
  // A changed file that could not be decoded is absent from the API too.
  for (const id of delta.changed) merged.delete(id);
  for (const row of rows) merged.set(row.id, row);
  const list = [...merged.values()];
  if (name === "runs") return list.sort((a, b) => b.id.localeCompare(a.id)).slice(0, RUN_LIMIT);
  if (name === "queue") return list.sort(queueOrder);
  return sortTalks(list);
}

function loadStore(name, url, change, apply, settled) {
  cancelStoreRetry(name);
  let flight = storeReads.get(name);
  if (flight) {
    // An explicit refresh needs a whole read even if followed by a delta.
    const whole = !change || !change.delta || Boolean(flight.pending && flight.pending.whole);
    const previous = flight.pending && flight.pending.change;
    if (change && previous && change.rev === previous.rev) {
      // The question and queue refresh paths can enqueue the same event.
      // Keep a delta chain already merged through that revision.
      change = previous;
    } else if (change && change.delta && previous && previous.delta && change.delta.base === previous.rev) {
      const changed = new Set(previous.delta.changed);
      const removed = new Set(previous.delta.removed);
      for (const id of change.delta.removed) { changed.delete(id); removed.add(id); }
      for (const id of change.delta.changed) { removed.delete(id); changed.add(id); }
      change = { rev: change.rev, delta: {
        base: previous.delta.base, changed: [...changed], removed: [...removed],
      } };
    }
    flight.pending = {
      change: change || previous,
      whole,
    };
    return flight.promise;
  }
  flight = { pending: { change }, promise: null };
  storeReads.set(name, flight);
  flight.promise = (async () => {
    try {
      while (flight.pending) {
        const request = flight.pending;
        flight.pending = null;
        const target = request.change;
        const delta = target && target.delta;
        const partial = Boolean(!request.whole && delta && delta.base === state.rev[name] && state[name] !== null
          // Replenish the 50-row window after deletion or an unreadable row.
          && (name !== "runs" || delta.removed.length === 0));
        const snapshot = state[name] !== null;
        const observedAt = Date.now();
        const observed = new Map([...state.talkWaits].map(([id, wait]) => [id, {
          generation: wait.generation, startedAt: observedAt,
        }]));
        try {
          const endpoint = partial
            ? `${url}${url.includes("?") ? "&" : "?"}ids=${encodeURIComponent(delta.changed.join(","))}` : url;
          let rows;
          const paged = !partial && (name === "queue" || name === "talks");
          if (partial && name === "talks") {
            // Coalesced notifications can exceed the endpoint's 50-row cap.
            // Fetch every batch before merging or acknowledging the revision.
            rows = [];
            for (let i = 0; i < delta.changed.length; i += 50) {
              const ids = delta.changed.slice(i, i + 50);
              const batch = await getTalkRows(`${url}${url.includes("?") ? "&" : "?"}ids=${encodeURIComponent(ids.join(","))}`);
              rows.push(...batch);
            }
          } else if (paged) {
            let cursor = null;
            const collected = new Map();
            if (name === "talks" && olderTalksRead) olderTalksRead.superseded = true;
            const loadedTalkIds = name === "talks" ? (state.talks || []).map(row => row.id) : [];
            do {
              const pageUrl = `${url}/page${cursor ? `?before=${encodeURIComponent(cursor)}` : ""}`;
              const page = name === "talks" ? await getTalkRows(pageUrl) : await getJson(pageUrl);
              for (const row of page.rows) collected.set(row.id, row);
              // Keep the old snapshot while refreshing; remove deleted rows
              // only after a complete enumeration. New pages retain DOM nodes.
              const visible = new Map((state[name] || []).map(row => [row.id, row]));
              for (const row of collected.values()) visible.set(row.id, row);
              cursor = page.next;
              if (name === "talks") talksNext = cursor;
              apply(mergeStore(name, [...visible.values()], { changed: [], removed: [] }), true, observed, page.rows);
              if (name === "talks" && !state.talksOwnerOnly) break;
              sectionNotice(`${name}-h`, `${name}-load-state`, cursor
                ? (name === "talks" ? "Searching older conversations for owner decisions…" : "Loading older entries…")
                : "", null, { pending: Boolean(cursor), snapshot });
              // Finish the frozen membership walk even under continuous
              // writes. Queued deltas reconcile it after every page is shown.
            } while (cursor);
            // A reload renews closed-history membership without walking all
            // history. Revalidate only the rows already loaded, in API batches,
            // so deleted/corrupt files disappear and close transitions survive.
            const retained = loadedTalkIds.filter(id => !collected.has(id));
            for (let i = 0; i < retained.length; i += 50) {
              const batch = await getTalkRows(`${url}?ids=${encodeURIComponent(retained.slice(i, i + 50).join(","))}`);
              for (const row of batch) collected.set(row.id, row);
            }
            rows = mergeStore(name, [...collected.values()], {
              changed: (state[name] || []).map(row => row.id), removed: [],
            });
          } else {
            rows = name === "talks" ? await getTalkRows(endpoint) : await getJson(endpoint);
          }
          if (partial && name === "runs" && delta.changed.some((id) =>
            state.runs.some((run) => run.id === id) && !rows.some((row) => row.id === id))) {
            rows = await getJson(url);
            apply(rows, false, observed, rows);
          } else {
            apply(partial ? mergeStore(name, rows, delta) : rows, partial || paged, observed, rows, partial ? delta : null);
          }
          // Only successful reads acknowledge the target. A later notification
          // may already be queued; its base will be checked on the next read.
          if (target) state.rev[name] = target.rev;
          cancelStoreRetry(name);
          sectionNotice(`${name === "queue" ? "queue" : name}-h`, `${name}-load-state`, "");
          if (name === "talks") showOlderTalks();
          ok();
          settled?.(null);
        } catch (error) {
          state.rev[name] = null;
          sectionNotice(`${name}-h`, `${name}-load-state`, `Could not load ${name}: ${error.message}`, () => loadStore(name, url, null, apply, settled));
          settled?.(error);
          // Even the final change must recover while SSE stays connected:
          // health otherwise polls without applying revisions in that state.
          cancelStoreRetry(name);
          storeRetryTimers.set(name, setTimeout(() => {
            storeRetryTimers.delete(name);
            if (!storeReads.has(name)) loadStore(name, url, target && { rev: target.rev }, apply, settled);
          }, 3000));
        }
      }
    } finally { storeReads.delete(name); }
  })();
  return flight.promise;
}

function loadRuns(change) {
  return loadStore("runs", API.runs(RUN_LIMIT), change, (list, partial) => {
    state.runs = list;
    renderStoreList(partial, renderRuns);
    refreshSearch("runs");
  });
}

function loadQueue(change) {
  return loadStore("queue", API.queue, change, (list, partial) => {
    state.queue = list;
    renderStoreList(partial, renderQueue);
    refreshSearch("tasks");
  });
}

async function loadStats({ background = false, queueOnly = false } = {}) {
  const params = new URLSearchParams({ runs_only: "true" });
  if (state.statsRepo) params.set("repo", state.statsRepo);
  if (state.statsAll) params.set("all", "true");
  const query = params.toString();
  const key = `stats:${query}`;
  for (const [name, job] of detailSections) {
    if (!queueOnly && name.startsWith("stats:") && name !== "stats:queue" && name !== key) {
      job.controller.abort();
      detailSections.delete(name);
    }
  }
  if (!queueOnly) sectionNotice("stats-h", "stats-load-state", "Loading statistics…", null, { pending: true, snapshot: state.stats !== null });
  show($("stats-queue-scope-note"), !!state.statsRepo);
  sectionNotice("stats-queue-tiles", "stats-queue-state", "Loading queue…", null, { pending: true, snapshot: state.statsQueue != null });
  const queue = sectionRequest("stats:queue", `${API.stats}/queue`, counts => {
    state.statsQueue = counts;
    renderStatsQueue(counts);
    sectionNotice("stats-queue-tiles", "stats-queue-state", "");
    ok();
  }, error => {
    sectionNotice("stats-queue-tiles", "stats-queue-state", `Queue: ${error.message}`, () => loadStats());
    failFor(background, `Could not load statistics: ${error.message}`, error);
  }, false, background);
  if (queueOnly) return queue;
  const history = sectionRequest(key, query ? `${API.stats}?${query}` : API.stats, stats => {
    state.stats = stats;
    sectionNotice("stats-h", "stats-load-state", "");
    renderStats();
    ok();
  }, error => {
    sectionNotice("stats-h", "stats-load-state", `Statistics: ${error.message}`, () => loadStats());
    failFor(background, `Could not load statistics: ${error.message}`, error);
  }, false, background);
  await Promise.allSettled([queue, history]);
}

/* The repository selector's change handler - switches state.statsRepo and
   refetches, same as any other filter control in this file. */
function toggleStatsAll(checked) {
  state.statsAll = !!checked;
  loadStats();
}

function selectStatsRepo(value) {
  state.statsRepo = value || null;
  loadStats();
}

/* Questions are loaded whole rather than by id: the list is short by nature —
   a backlog of them would mean the loop had been stalled for days — and one
   fetch keeps the runs list, the ask bar and the open run in agreement about
   which runs are parked. */
let questionOriginGeneration = 0;
let questionOriginController = null;
let questionOriginsStarted = false;

function loadQuestionOrigins() {
  const generation = ++questionOriginGeneration;
  if (questionOriginController) questionOriginController.abort();
  const controller = new AbortController();
  questionOriginController = controller;
  if (!questionOriginsStarted) {
    questionOriginsStarted = true;
    sectionNotice("questions-h", "questions-origin-state", "Loading question origins…", null, { pending: true });
  }
  return getJson(`${API.questions}/origins`, { signal: controller.signal }).then(origins => {
    if (generation !== questionOriginGeneration) return;
    const byId = new Map(origins.map(origin => [origin.id, origin]));
    let incomplete = false;
    state.questions = state.questions.map(question => {
      const origin = byId.get(question.id);
      if (!origin || origin.record_revision !== question.record_revision) {
        incomplete = true;
        return { ...question, can_consult_chat: false };
      }
      return { ...question, origin_chat: origin.origin_chat,
        origin_chat_closed: origin.origin_chat_closed, can_consult_chat: origin.can_consult_chat };
    });
    renderQuestionOrigins();
    sectionNotice("questions-h", "questions-origin-state", incomplete ? "Questions changed while loading origins. Retry." : "", incomplete ? () => loadQuestions() : null);
  }).catch(error => {
    if (generation !== questionOriginGeneration || error.name === "AbortError") return;
    sectionNotice("questions-h", "questions-origin-state", `Question origins: ${error.message}`, () => loadQuestions());
  });
}

function loadQuestions() {
  ++questionOriginGeneration;
  if (questionOriginController) questionOriginController.abort();
  return loadStore("questions", `${API.questions}/core`, null, list => {
    const previousById = new Map((state.questions || []).map(question => [question.id, question]));
    /* An open free-text decision routed to a task chat is decided there through
       the chat agent, so it is not a card. A merge approval stays a card: if the
       chat turn failed or never offered the buttons, the owner still has the
       record, its "Open chat" link and the hold choice. */
    state.questions = sortQuestions((Array.isArray(list) ? list : []).filter(question => !(question.routed_task && !question.merge_target && question.status === "open")).map(question => {
      const previous = previousById.get(question.id);
      if (!previous || previous.record_revision !== question.record_revision) return question;
      // Core rows omit origins; retain them until the fresh lookup completes.
      return { ...question, origin_chat: previous.origin_chat,
        origin_chat_closed: previous.origin_chat_closed, can_consult_chat: previous.can_consult_chat };
    }));
    renderQuestions();
    renderAskBar();
    /* A run's `waiting` only means something next to the questions, so both
       views are re-rendered from the answer, not from the run revision. The
       Queue is included for the same reason: a task blocked on a question id
       cannot be told apart from one blocked on an unresolved id until this
       lands (see `classifyBlockedBy`). */
    renderRuns();
    renderQueue();
    if (state.route.name === "run" && state.detail.run) renderRunDetail();
    if (state.questions.length) loadQuestionOrigins();
    else sectionNotice("questions-h", "questions-origin-state", "");
  });
}

/* ---- notification centre ------------------------------------------------
 * Not a question: nothing waits on these and there is nothing to answer. The
 * bell's badge is the unread count; before /api/notifications has answered it
 * falls back to health's own count. Every string from the API is rendered as
 * text, and the one URL goes through forgeUrl(). */
/* ---- durable pending decisions ------------------------------------------ */
const decisionState = { items: [], unreadable: 0, migrationErrors: [], loaded: false, loading: false, error: null, focus: null };
const decisionLabels = {
  awaiting_owner: "Awaiting owner", queued: "Queued", in_progress: "In progress",
  retry_needed: "Needs retry or result check", resolved: "Resolved",
};
// Pure: the phase comes only from status / retry_safe / legacy_settled.
function decisionPhase(d) {
  switch (d.status) {
    case "awaiting_owner": return { key: "awaiting", label: decisionLabels.awaiting_owner, glyph: "?", tone: "waiting" };
    case "queued": return { key: "queued", label: decisionLabels.queued, glyph: "\u2026", tone: "prep" };
    case "in_progress": return { key: "progress", label: decisionLabels.in_progress, glyph: "\u25b6", tone: "prep" };
    case "retry_needed":
      return d.retry_safe
        ? { key: "retry", label: "Retry needed", glyph: "!", tone: "blocked" }
        : { key: "check", label: "Result check needed", glyph: "!", tone: "blocked" };
    case "resolved":
      if (d.closure === "obsolete") return { key: "obsolete", label: "Resolved: obsolete target", glyph: "\u2713", tone: "answered" };
      return d.legacy_settled || d.closure === "owner_settled"
        ? { key: "settled", label: "Resolved: settled by owner", glyph: "\u2713", tone: "answered" }
        : { key: "done", label: decisionLabels.resolved, glyph: "\u2713", tone: "answered" };
    default: return { key: "unknown", label: String(d.status), glyph: "?", tone: "waiting" };
  }
}
function decisionGuidance(d) {
  switch (d.status) {
    case "awaiting_owner": return "Open the owning chat to discuss or request an operation. A reply alone is not a confirmed outcome.";
    case "queued": return "The request is recorded and waiting for a confirmed effect. It may already have been delivered; do not submit it again.";
    case "in_progress": return "The consumer has started the operation. Wait for its result and confirmed receipt.";
    case "resolved": return d.closure === "obsolete"
      ? "The original target is no longer actionable. No request was replayed; see the recorded observation below."
      : d.legacy_settled || d.closure === "owner_settled"
      ? "Explicitly settled by the owner. Settlement records that no work remains; it does not confirm that the operation was applied. See the recorded reason below."
      : "Completed by a confirmed effect receipt or explicit settlement. Check the recorded outcome in history; a resolved item does not always mean an operation was applied.";
    case "retry_needed":
      if (d.retry_safe && d.request) return "No effect began on the last attempt. Resolve the reported cause, then ask the owning chat to retry the same recorded request, or explicitly settle with a reason if no work remains.";
      return "The outcome is not confirmed. Ask the owning chat to reconcile-decision using this inquiry ID: it checks durable evidence without replaying the operation. If the owner confirms no work remains, request settle-decision with an explicit reason, where supported. An uncertain effect must be reconciled before retrying.";
    default: return "Inspect the recorded history in the owning chat before taking action.";
  }
}
function decisionChatLink(item) {
  return item.chat ? `#/chat/${encodeURIComponent(item.chat)}/inquiry/${encodeURIComponent(item.id)}` : null;
}
function decisionCard(item, tag = "li") {
  const d = item.decision;
  const phase = decisionPhase(d);
  const card = el(tag, { class: "decision-card panel", "data-decision-id": item.id, "data-phase": phase.key },
    el("span", { class: "chip decision-status", "data-status": phase.tone, "data-glyph": phase.glyph, text: phase.label }),
    el("h2", { text: d.reason }),
    el("p", { class: "decision-meta", text: `Inquiry ${item.id}${item.task ? ` · Task ${item.task}` : " · Owning task unavailable"}` }),
    el("p", { class: "decision-guidance", text: decisionGuidance(d) }));
  const attentionLabels = {
    receipt_check: "Receipt verification", in_flight: "Effect in flight",
    release_followup: "Release follow-up", stale_target: "Target changed or closed",
  };
  if (attentionLabels[item.attention]) card.append(el("p", { class: "decision-meta", text: attentionLabels[item.attention] }));
  if (item.next_step) card.append(el("p", { class: "decision-guidance", text: item.next_step }));
  if (item.last_observation) card.append(el("p", { class: "decision-meta", text: `Last observation: ${item.last_observation}` }));
  if (d.status === "retry_needed" && !d.request) card.append(el("p", { class: "decision-status", text: "No operation request recorded · outcome unconfirmed. Saved replies do not prove completion." }));
  card.append(el("div", { class: "decision-links" },
    ...(item.chat ? [el("a", { class: "btn btn-quiet", href: decisionChatLink(item), text: "Open inquiry in chat" })] : []),
    ...(item.task ? [el("a", { class: "btn btn-quiet", href: `#/tasks/${encodeURIComponent(item.task)}`, text: "View task" })] : []),
    ...(item.run ? [el("a", { class: "btn btn-quiet", href: `#/runs/${encodeURIComponent(item.run)}`, text: "View run" })] : [])));
  if (!item.chat) card.append(el("p", { text: "No owning chat is available. Restore verified original ownership, or ask an existing authorized chat to reconcile this inquiry ID. Do not guess a delivery destination. Explicit settlement requires the owner's confirmation that no work remains and a reason." }));
  if (d.error) card.append(el("p", { class: "decision-error", text: d.error }));
  if (item.delivery_error) card.append(el("p", { class: "decision-error", text: `Delivery issue (separate from outcome): ${item.delivery_error}` }));
  if (d.request) card.append(el("details", { "data-section": "request" }, el("summary", { text: "Recorded request (not proof of completion)" }), el("pre", { text: d.request })));
  if (item.display) card.append(el("details", { "data-section": "context", open: tag !== "li" }, el("summary", { text: "Inquiry context" }),
    renderNoticeDisplay({ facts: item.display })));
  if (d.history.length) {
    const latest = d.history[d.history.length - 1];
    card.append(el("p", { class: "decision-meta" }, "Last recorded update: ", el("time", { datetime: latest.at, text: latest.at })));
    card.append(el("details", { "data-section": "history" }, el("summary", { text: `Outcome and status history (${d.history.length})` }),
      el("ol", {}, d.history.map(event => el("li", {},
        el("strong", { text: decisionLabels[event.status] || event.status }), " · ",
        el("time", { datetime: event.at, text: event.at }), el("p", { class: "decision-evidence", text: event.evidence }))))));
  } else card.append(el("p", { class: "decision-meta", text: "No outcome history recorded." }));
  return card;
}
// Reuse unchanged cards so refreshes retain focus and expanded evidence.
function renderDecisionList(list, items) {
  const old = new Map([...list.children].map(card => [card.dataset.decisionId, card]));
  const focused = document.activeElement;
  let replacementFocus = null;
  const cards = items.map(item => {
    const prior = old.get(item.id);
    const signature = JSON.stringify(item);
    if (prior && prior.decisionSignature === signature) return prior;
    const card = decisionCard(item);
    card.decisionSignature = signature;
    if (prior) {
      for (const details of prior.querySelectorAll("details[data-section]")) {
        const next = card.querySelector(`details[data-section="${details.dataset.section}"]`);
        if (next) next.open = details.open;
      }
      if (prior.contains(focused)) {
        const candidates = [...card.querySelectorAll("a, summary")];
        replacementFocus = candidates.find(node => focused.tagName === "A"
          ? node.getAttribute("href") === focused.getAttribute("href")
          : node.parentElement.dataset.section === focused.parentElement.dataset.section);
      }
    }
    return card;
  });
  if (cards.length !== list.children.length || cards.some((card, i) => card !== list.children[i])) {
    const retainFocus = list.contains(focused);
    list.replaceChildren(...cards);
    if (replacementFocus) replacementFocus.focus({ preventScroll: true });
    else if (retainFocus && focused.isConnected) focused.focus({ preventScroll: true });
  }
}
function renderDecisions() {
  const active = decisionState.items.filter(item => item.decision.status !== "resolved");
  const resolved = decisionState.items.filter(item => item.decision.status === "resolved");
  const owner = active.filter(item => item.attention === "owner_choice");
  const checks = active.filter(item => item.attention !== "owner_choice");
  const counts = `${owner.length} owner choices · ${checks.length} receipt verification · ${resolved.length} resolved (history)`;
  const incomplete = decisionState.unreadable || decisionState.migrationErrors.length;
  for (const id of ["decision-badge-rail", "decision-badge-dock"]) {
    const badge = $(id);
    setText(badge, String(owner.length)); show(badge, owner.length > 0);
    badge.setAttribute("aria-label", `${owner.length} owner choices${decisionState.error ? " (last loaded; refresh failed)" : incomplete ? " (partial list)" : ""}`);
  }
  setText($("decisions-count"), decisionState.error
    ? decisionState.loaded ? `Refresh failed · last loaded: ${counts}` : "Unable to load decisions"
    : decisionState.loaded ? `${counts}${incomplete ? " · partial list" : ""}` : "Loading…");
  const problems = decisionState.migrationErrors.map(issue => `${issue.id}: ${issue.reason}`);
  if (decisionState.unreadable) problems.unshift(`${decisionState.unreadable} records could not be read and are excluded from these counts.`);
  if (decisionState.migrationErrors.length) problems.unshift("Some historical records could not be imported. Counts cover only loaded inquiries.");
  if (decisionState.error) problems.unshift(`Could not refresh decisions. ${decisionState.loaded ? "Showing the last loaded list; counts may be out of date. " : ""}${decisionState.error}`);
  const warning = problems.join("\n");
  show($("decisions-error"), Boolean(warning));
  if (warning) $("decisions-error").replaceChildren(
    el("p", { class: "decision-error", text: warning }), el("button", { class: "btn btn-quiet", type: "button", text: "Retry loading", onclick: () => loadDecisions() }));
  renderDecisionList($("decisions-list"), owner);
  renderDecisionList($("decisions-checks"), checks);
  setText($("decisions-verification").querySelector("summary"), `Receipt verification (${checks.length})`);
  show($("decisions-verification"), checks.length > 0);
  renderDecisionList($("decisions-resolved"), resolved);
  setText($("decisions-history").querySelector("summary"), `Resolved history (${resolved.length})`);
  show($("decisions-empty"), decisionState.loaded && !active.length && !warning);
  show($("decisions-history"), resolved.length > 0);
}
async function loadDecisions() {
  if (decisionState.loading) return;
  decisionState.loading = true;
  try {
    const result = await getJson(API.decisions);
    decisionState.items = result.items;
    decisionState.unreadable = result.unreadable;
    decisionState.migrationErrors = result.migration_errors || [];
    decisionState.loaded = true;
    decisionState.error = null;
  } catch (error) { decisionState.error = error.message; }
  finally { decisionState.loading = false; renderDecisions(); }
}
async function loadInquiry(chat, id) {
  const key = `${chat}/${id || ""}`;
  decisionState.focus = key;
  const box = $("talk-inquiry");
  show(box, Boolean(id));
  if (!id) { box.replaceChildren(); return; }
  box.replaceChildren(el("p", { text: "Loading inquiry…" }));
  try {
    const item = await getJson(`${API.decisions}/${encodeURIComponent(id)}`);
    if (decisionState.focus !== key) return;
    if (item.chat !== chat) throw new Error("This inquiry belongs to another chat.");
    box.replaceChildren(decisionCard(item, "article"),
      el("a", { class: "btn btn-quiet", href: "#/decisions", text: "Back to pending decisions" }));
    requestAnimationFrame(() => {
      if (decisionState.focus === key) { box.scrollIntoView({ block: "start" }); box.focus({ preventScroll: true }); }
    });
  } catch (error) {
    if (decisionState.focus !== key) return;
    box.replaceChildren(el("p", { role: "alert", text: error.message }),
      el("button", { type: "button", class: "btn btn-quiet", text: "Retry loading", onclick: () => loadInquiry(chat, id) }));
  }
}

async function loadNotifications() {
  if (!decisionState.loaded) loadDecisions();
  try {
    const out = await getJson(API.notifications);
    state.notices = { unread: Number(out.unread) || 0, items: Array.isArray(out.items) ? out.items : [] };
    renderNotifications();
    renderBell();
    ok();
  } catch (error) {
    failBackground(`Could not load notifications: ${error.message}`, error);
  }
}

function unreadNotices() {
  if (state.notices) return state.notices.unread;
  return Number(state.health && state.health.notifications_unread) || 0;
}

function renderBell() {
  const n = unreadNotices();
  const badge = $("bell-badge");
  setText(badge, n > 99 ? "99+" : n);
  show(badge, n > 0);
  setAttr($("bell"), "aria-label", n > 0 ? `Notifications, ${n} unread` : "Notifications");
}

function noticeCoveredBy(qid) {
  if (!qid) return null;
  const short = shortId(qid);
  const q = state.questions?.find((item) => item.id === qid);
  if (q && q.status !== "open") {
    return el("span", { text: `Question ${short} (resolved)` });
  }
  if (state.questions && !q) {
    return el("span", { text: `Question ${short} (closed)` });
  }
  // Only the server's answerable_question supplies a response action. A
  // historical association must not solicit an answer during a refresh race.
  return el("span", { text: `Associated question ${short}` });
}

function noticeLink(link) {
  if (!link) return null;
  if (link.kind === "run") return el("a", { href: `#/runs/${encodeURIComponent(link.id)}`, text: `Run ${shortId(link.id)}` });
  if (link.kind === "task") return el("a", { href: `#/tasks/${encodeURIComponent(link.id)}`, text: `Task ${shortId(link.id)}` });
  if (link.kind === "url") {
    const href = forgeUrl(link.url);
    return href ? el("a", { href, target: "_blank", rel: "noopener noreferrer", text: "Open link" }) : null;
  }
  return null;
}

async function noticeAction(url, failure) {
  try {
    await postJson(url);
    await loadNotifications();
  } catch (error) {
    fail(`${failure}: ${error.message}`);
  }
}

function renderNotifications() {
  const list = $("notifications-list");
  const data = state.notices;
  if (!data) return;
  const items = data.items;
  setText($("notifications-count"), items.length === 0 ? "All clear." : `${plural(data.unread, "unread", "unread")} of ${items.length}`);
  show($("notifications-empty"), items.length === 0);
  show($("notifications-read-all"), data.unread > 0);
  clear(list);
  for (const n of items) {
    const at = when(n.last_at);
    const questionLink = n.answerable_question ? el("a", {
      href: `#/questions/${encodeURIComponent(n.answerable_question)}`,
      text: "Open question to respond",
    }) : null;
    const subjectLink = noticeLink(n.link);
    const link = questionLink || subjectLink;
    const unread = !n.read_at;
    /* The link itself is the one reliable tap target on a phone, but it is a
       small piece of text at the end of the meta row - a tap on the message,
       the timestamp, or the card's own padding landed on nothing. Forward
       such a tap to the link's own click rather than duplicating what it
       does (hash route vs. a new tab), and get out of the way of the
       actions row: `.closest("a, button")` lets Mark read / Dismiss and the
       link's own click keep behaving exactly as before. */
    const card = el("li", { class: "notice", "data-sev": n.severity, "data-read": unread ? "0" : "1",
      onclick: link ? (event) => { if (!event.target.closest("a, button")) link.click(); } : null },
      linkify(el("div", { class: "notice-msg" }), n.message),
      el("div", { class: "notice-meta" },
        el("span", { text: { info: "Information", warn: "Warning", error: "Error" }[n.severity] || "Notification" }),
        el("time", { datetime: n.last_at, title: at.title, text: at.text }),
        n.count > 1 ? el("span", { text: `\u00d7${n.count}` }) : null,
        el("span", { text: questionLink ? "Related open question" : "Notification · no reply here" }),
        link,
        questionLink ? subjectLink : noticeCoveredBy(n.covered_by)),
      el("div", { class: "notice-actions" },
        unread ? el("button", { class: "btn btn-quiet", type: "button", text: "Mark read",
          onclick: () => noticeAction(API.notificationRead(n.id), "Could not mark read") }) : null,
        el("button", { class: "btn btn-quiet", type: "button", text: "Dismiss",
          onclick: () => noticeAction(API.notificationDismiss(n.id), "Could not dismiss") })));
    list.append(card);
  }
}

$("notifications-read-all").addEventListener("click", () =>
  noticeAction(API.notificationsReadAll, "Could not mark all read"));

/* A restart hands the address from one process to the next, and the gap is
   meant to be sub-second (see `bind_waiting` server-side) - a fetch landing
   in it is not a fault. Reported as an error it used to read
   `Cannot reach magi: Failed to fetch` with a Retry button that fixed
   nothing: this page already retries on its own by polling health, and
   reconnects the moment the successor is listening. Returns whether it
   handled the failure, so `loadHealth` knows not to also call `fail`.
   `UPGRADE_WAIT_LIMIT_MS` is the one exception - past it, patience stops
   being the right read and a human is told instead. */
function reportUnreachableDuringUpgrade(error) {
  const upgradeInfo = state.health && state.health.upgrade;
  if (!upgradeInfo || !UPGRADE_BUSY_STAGES.has(upgradeInfo.stage)) return false;
  if (upgradeOverdue(upgradeInfo, false)) {
    fail(`Cannot reach magi: ${error.message}. It was replacing itself with ${upgradeInfo.to || "a new release"} and has not come back in over an hour — check on it by hand.`);
    return true;
  }
  setAttr($("daemon"), "data-state", "upgrading");
  setAttr($("daemon"), "data-owned", null);
  const why = $("loop-why");
  setText(why, "The deck is restarting on the new build. This page reconnects on its own.");
  show(why, true);
  show($("loop-toggle"), false);
  return true;
}

/* Background health failures at the network level, tracked in one place.
   `gen` moves on every resume so a slow failure from before it is ignored. */
const unreachable = { since: null, failures: 0, gen: 0 };

function resetUnreachable() {
  unreachable.since = null;
  unreachable.failures = 0;
}

/* Hides only the banner this grace logic raised, never a save failure. */
function clearUnreachableBanner() {
  const box = $("alert");
  if (box.getAttribute("data-kind") === "unreachable") show(box, false);
}

/* The page came back (unlocked, online, restored from the back-forward
   cache): whatever failed before is stale, so forget it and ask again now. */
function resumeConnection() {
  unreachable.gen += 1;
  resetUnreachable();
  clearUnreachableBanner();
  const health = loadHealth({ applyRevisions: true });
  observeRunProgress(true);
  return health;
}

/* A background refresh (not a person's action) that failed. A network-level
   failure waits out the same grace period as the health poll and shares its
   clock; it never advances the failure count, so parallel loaders cannot
   shorten the grace. Anything else is reported at once. */
function failBackground(message, error) {
  if (error.status || error instanceof SyntaxError) { fail(message); return; }
  if (navigator.onLine === false) return;
  const now = Date.now();
  if (unreachable.since === null) unreachable.since = now;
  if (unreachable.failures >= UNREACHABLE_GRACE_FAILURES
    && now - unreachable.since >= UNREACHABLE_GRACE_MS) {
    fail(message, "unreachable");
  }
}

/* A person's own action is reported at once; a refresh gets the grace. */
function failFor(background, message, error) {
  if (background) failBackground(message, error);
  else fail(message);
}

/* Wake, stream fallback and the health interval share one consumer. Keep one
   trailing read: an event received during I/O may describe newer disk state. */
let healthFlight = null;
function loadHealth({ applyRevisions = false, explicit = false } = {}) {
  if (healthFlight) {
    const pending = healthFlight.pending || {};
    healthFlight.pending = {
      applyRevisions: applyRevisions || pending.applyRevisions,
      explicit: explicit || pending.explicit,
    };
    return healthFlight.promise;
  }
  const job = { pending: { applyRevisions, explicit } };
  healthFlight = job;
  job.promise = (async () => {
    try {
      while (job.pending) {
        const options = job.pending;
        job.pending = null;
        await loadHealthOnce(options);
      }
    } finally { if (healthFlight === job) healthFlight = null; }
  })();
  return job.promise;
}

/* `explicit` is for a person's own action (Retry): reported at once. */
async function loadHealthOnce({ applyRevisions = false, explicit = false } = {}) {
  const gen = unreachable.gen;
  const controller = new AbortController();
  // A pre-sleep fetch must not occupy the single flight indefinitely.
  const timeout = setTimeout(() => controller.abort(), 15000);
  try {
    const health = await getJson(API.health, { signal: controller.signal });
    if (gen !== unreachable.gen) return;
    state.health = health;
    state.healthError = null;
    renderBell();
    /* Through applyLoop rather than a bare render, so a loop that went quiet
       between ticks is confirmed here too: with the stream up, this interval
       is the only thing that asks. */
    if (state.health.loop) applyLoop(state.health.loop);
    else renderLoop();
    /* health.questions_needs_owner is the count until /api/questions has
       answered, so the indicator is right on the very first paint. */
    renderAskBar();
    // Related reads may remain pending independently of a healthy server.
    // Do not let them hold the health flight and block future polls or Retry.
    if (applyRevisions) applyRevisions_(health).catch(error =>
      failBackground(`Could not refresh data: ${error.message}`, error));
    resetUnreachable();
    ok();
  } catch (error) {
    if (gen !== unreachable.gen) return;
    const network = !error.status && !(error instanceof SyntaxError);
    if (!network) {
      state.healthError = error.message;
      renderLoop();
    }
    if (network && !explicit && navigator.onLine === false) {
      /* Offline is not "magi is down"; the browser will say online again. */
      resetUnreachable();
      clearUnreachableBanner();
      return;
    }
    if (reportUnreachableDuringUpgrade(error)) return;
    const message = `Cannot reach magi: ${error.message}`;
    if (!network || explicit) {
      fail(message);
      return;
    }
    const now = Date.now();
    if (unreachable.since === null) unreachable.since = now;
    unreachable.failures += 1;
    if (unreachable.failures >= UNREACHABLE_GRACE_FAILURES
      && now - unreachable.since >= UNREACHABLE_GRACE_MS) {
      fail(message, "unreachable");
    }
  } finally { clearTimeout(timeout); }
}

const runDetailRequests = new Map();
function nextRunRequest(id) {
  const request = (runDetailRequests.get(id) || 0) + 1;
  runDetailRequests.set(id, request);
  return request;
}

function runShell(id, summary) {
  return {
    id,
    run: summary ? { ...summary, isShell: true } : null,
    report: null,
    reportView: null,
    reportLoading: true,
  };
}

function loadRawReport(id) {
  const detail = state.detail;
  return sectionRequest(`run:${id}:raw`, API.report(id), text => {
    if (state.detail !== detail) return;
    detail.report = text;
    sectionNotice("run-report-note", "run-raw-state", "");
    renderReportCards();
  }, error => {
    if (state.detail !== detail) return;
    sectionNotice("run-report-note", "run-raw-state", `Text report: ${error.message}`, () => loadRawReport(id));
  }, true);
}

/* Retain editable fields and focus while related evidence is being checked.
   aria-disabled plus capture guards also leaves a focused button in place. */
function setRunEvidencePending(pending) {
  state.detail.evidencePending = pending;
  for (const id of ["run-ask-panel", "run-land-panel", "run-actions-box", "run-fold-merged-box", "run-delete-box"]) {
    const box = $(id);
    if (!box) continue;
    if (!box.dataset.evidenceGuard) {
      box.dataset.evidenceGuard = "true";
      for (const event of ["click", "submit"]) box.addEventListener(event, e => {
        if (e.target.closest(".ask-panel, .question-identity")) return;
        if ((state.detail.evidencePending || state.detail.evidenceError)
            && (e.type === "submit" || e.target.closest("button, input[type=submit]"))) {
          e.preventDefault();
          e.stopImmediatePropagation();
        }
      }, true);
    }
    for (const button of box.querySelectorAll("button, input[type=submit]")) {
      if (button.closest(".ask-panel, .question-identity")) continue;
      if (pending || state.detail.evidenceError) {
        if (!button.hasAttribute("data-evidence-disabled")) {
          button.dataset.evidenceDisabled = button.getAttribute("aria-disabled") || "";
        }
        button.setAttribute("aria-disabled", "true");
      } else if (button.hasAttribute("data-evidence-disabled")) {
        const previous = button.dataset.evidenceDisabled;
        if (previous) button.setAttribute("aria-disabled", previous);
        else button.removeAttribute("aria-disabled");
        delete button.dataset.evidenceDisabled;
      }
    }
  }
}

async function loadRun(id, { background = false } = {}) {
  // An ordinary duplicate joins the current read without replacing its
  // callbacks or staging. Only a change signal requests a trailing refresh.
  if (!background && state.detail.id === id) {
    const pending = ["core", "evidence", "report"]
      .map(section => detailSections.get(`run:${id}:${section}`))
      .filter(Boolean);
    if (pending.length) {
      await Promise.allSettled(pending.map(job => job.promise));
      return;
    }
  }
  const requestId = nextRunRequest(id);
  const observedSince = Date.now();
  if (state.detail.id !== id) {
    state.detail = runShell(id, (state.runs || []).find(r => r.id === id));
    sectionNotice("run-report-note", "run-report-state", "");
    sectionNotice("run-report-note", "run-raw-state", "");
    renderRunDetail();
  }
  const detail = state.detail;
  const current = () => state.detail === detail && runDetailRequests.get(id) === requestId;
  const retry = () => loadRun(id, { background: true });
  sectionNotice("run-meta", "run-core-state", "Loading run…", null, { pending: true, snapshot: Boolean(detail.run && !detail.run.isShell) });
  // Only this refresh may stage responses or clear its pending notices.
  // Older reads can finish while sectionRequest starts the coalesced refresh.
  detail.core = null;
  detail.evidence = null;
  const retain = Boolean(detail.run && !detail.run.isShell);
  if (!retain) {
    detail.evidenceError = true;
    renderRunDetail();
  }
  setRunEvidencePending(true);
  sectionNotice("run-meta", "run-evidence-state", "Loading related status…", null, { pending: true, snapshot: retain });
  const applyEvidence = () => {
    if (!detail.core || !detail.evidence) return;
    if (!detail.core.updated_at || detail.core.updated_at !== detail.evidence.updated_at) {
      sectionNotice("run-meta", "run-evidence-state", "Run changed while loading related status. Retry.", retry);
      return;
    }
    // Core may have rendered first with evidence gated; leaving that state must
    // render even when the payloads are identical, or the gated sections stay empty.
    const wasGated = Boolean(detail.evidenceError);
    const unchanged = JSON.stringify(detail.run) === JSON.stringify(detail.evidence);
    detail.run = detail.evidence;
    detail.progressObservation = null;
    detail.progressObservedAt = observedSince;
    detail.evidenceError = false;
    detail.evidencePending = false;
    sectionNotice("run-meta", "run-evidence-state", "");
    if (wasGated || !unchanged) renderRunDetail();
    setRunEvidencePending(false);
  };
  const core = sectionRequest(`run:${id}:core`, `${API.run(id)}/core`, run => {
    if (!current()) return;
    detail.core = run;
    sectionNotice("run-meta", "run-core-state", "");
    if (!retain) {
      detail.run = run;
      detail.evidenceError = true;
      renderRunDetail();
      setRunEvidencePending(true);
    }
    applyEvidence();
  }, error => {
    if (current()) {
      detail.core = null;
      detail.evidenceError = true;
      sectionNotice("run-meta", "run-core-state", `Run: ${error.message}`, retry);
      if (!retain) renderRunDetail();
      setRunEvidencePending(false);
    }
  }, false, background);
  const evidence = sectionRequest(`run:${id}:evidence`, API.run(id), run => {
    if (!current()) return;
    detail.evidence = run;
    applyEvidence();
  }, error => {
    if (!current()) return;
    detail.evidence = null;
    detail.evidenceError = true;
    sectionNotice("run-meta", "run-evidence-state", `Related status: ${error.message}`, retry);
    if (!retain) renderRunDetail();
    setRunEvidencePending(false);
  }, false, background);
  const report = sectionRequest(`run:${id}:report`, API.reportJson(id), view => {
    if (!current()) return;
    detail.reportView = view;
    state.detail.reportLoading = false;
    sectionNotice("run-report-note", "run-report-state", "");
    renderReportCards();
    if (state.rawReport || view.schema !== REPORT_VIEW_SCHEMA || !Array.isArray(view.sections)) return loadRawReport(id);
  }, error => {
    if (!current()) return;
    state.detail.reportLoading = false;
    sectionNotice("run-report-note", "run-report-state", `Report: ${error.message}`, retry);
    if (!detail.reportView) {
      detail.reportView = { error: error.message };
      renderReportCards();
      return loadRawReport(id);
    }
  }, false, background);
  await Promise.allSettled([core, evidence, report]);
}

/* Named with a trailing underscore because `applyRevisions` is also the option
   name on loadHealth. */
async function applyRevisions_(source) {
  const queueRev = source.queue_rev;
  const runsRev = source.runs_rev;
  const questionsRev = source.questions_rev;
  const talksRev = source.talks_rev;
  const notificationsRev = source.notifications_rev;
  const jobs = [];
  let runDetailStale = false;
  if (queueRev !== state.rev.queue || runsRev !== state.rev.runs
    || questionsRev !== state.rev.questions || talksRev !== state.rev.talks) refreshReferences();


  /* Read before either revision below is overwritten: /api/stats aggregates
     both the run history and the live queue, so either moving makes it
     stale. Refetched only while the dashboard is actually on screen and the
     page has opened it at least once - see state.stats's own comment for why
     this does not also happen at boot. */
  const statsStale = state.stats !== null
    && (queueRev !== state.rev.queue || runsRev !== state.rev.runs);

  /* Same reason, read before the revisions are overwritten. */
  const taskStale = queueRev !== state.rev.queue || runsRev !== state.rev.runs
    || questionsRev !== state.rev.questions;
  const dependenciesStale = queueRev !== state.rev.queue || questionsRev !== state.rev.questions;
  const talkStale = queueRev !== state.rev.queue || talksRev !== state.rev.talks;
  /* Row status is derived from tasks, decisions and questions as well as the
     transcript, so those moving refreshes the list with no new message. */
  const talkStatusStale = queueRev !== state.rev.queue || questionsRev !== state.rev.questions
    || notificationsRev !== state.rev.notifications || runsRev !== state.rev.runs;

  if (notificationsRev !== state.rev.notifications || questionsRev !== state.rev.questions) {
    state.rev.notifications = notificationsRev;
    jobs.push(loadNotifications());
    jobs.push(loadDecisions());
  }

  if (queueRev !== state.rev.queue) {
    jobs.push(loadQueue({ rev: queueRev, delta: source.queue_delta }));
  }
  if (runsRev !== state.rev.runs || queueRev !== state.rev.queue) {
    jobs.push(loadRuns({ rev: runsRev, delta: queueRev === state.rev.queue ? source.runs_delta : null }));
    const delta = source.runs_delta;
    const detailChanged = queueRev !== state.rev.queue || !delta || delta.base !== state.rev.runs
      || [...delta.changed, ...delta.removed].includes(state.detail.id);
    if (detailChanged) runDetailStale = true;
  }
  /* Task detail also contains decision delivery/status, so question-only
     changes must refresh blockers even before the scheduler updates the task. */
  if (taskStale && state.taskDetail.id) {
    jobs.push(loadTask(state.taskDetail.id, { background: true }));
  }
  if (statsStale && state.route.name === "stats") {
    jobs.push(loadStats({ background: true, queueOnly: runsRev === state.rev.runs }));
  }
  if (dependenciesStale && state.route.name === "dependencies") {
    jobs.push(loadDependencies({ background: true }));
  }
  if (questionsRev !== state.rev.questions) {
    state.rev.questions = questionsRev;
    jobs.push(loadQuestions());
    runDetailStale = true;
    /* The queue may have moved in the same event; its real delta was queued
       above and a later request replaces a pending one, so reuse it. */
    jobs.push(loadQueue({ rev: queueRev, delta: queueRev !== state.rev.queue
      ? source.queue_delta : { base: state.rev.queue, changed: [], removed: [] } }));
    jobs.push(loadRuns({ rev: runsRev }));
  }
  /* A turn landing on disk is what bumps this, so it is also how the reply
     reaches a phone whose own POST is still outstanding. */
  if (talksRev !== state.rev.talks && !talkStatusStale) {
    jobs.push(loadTalks({ rev: talksRev, delta: source.talks_delta }));
  } else if (talkStatusStale && state.talks !== null) {
    /* A delta would only name changed transcripts; the whole window is cheap
       because the server caches parsed rows and the status evidence. */
    jobs.push(loadTalks({ rev: talksRev }));
  }
  if (talkStale && state.route.name === "talk" && state.talkDetail.id && !state.talkDetail.gone) {
    jobs.push(loadTalk(state.talkDetail.id, { background: true }));
  }
  /* Bumped by this process whenever the loop it owns starts, stops, claims or
     finishes, so a phone learns about a tap it did not make. Guarded on the
     field existing: a payload without it must not refetch every tick. */
  if (source.loop_rev !== undefined && source.loop_rev !== state.rev.loop) {
    state.rev.loop = source.loop_rev;
    jobs.push(loadLoop({ background: true }));
  }
  if (runDetailStale && state.route.name === "run" && state.detail.id) jobs.push(loadRun(state.detail.id, { background: true }));
  if (jobs.length) {
    const saidBefore = saidAt;
    await Promise.allSettled(jobs);
    /* Only the generic word, and only when nothing better was said: a job in
       this batch may have announced the loop stopping, and overwriting that
       with "Updated." would be the one sentence the operator needed lost. */
    if (saidAt === saidBefore) announce("Updated.");
  }
}

/* ---- live stream ------------------------------------------------------- */
function subscribe() {
  let stream;
  try {
    stream = new EventSource(API.events);
  } catch {
    return;   /* no EventSource: the health interval still refreshes revisions */
  }

  stream.addEventListener("open", () => {
    state.streamOpen = true;
    observeRunProgress(true);
    ok();
  });

  stream.addEventListener("change", (message) => {
    let payload;
    try {
      payload = JSON.parse(message.data);
    } catch {
      return;
    }
    state.streamOpen = true;
    applyRevisions_(payload);
  });

  /* EventSource reconnects on its own. The one thing it will not do is repair
     the data that went stale while it was down, so a single refresh is
     scheduled — debounced, because a server that is gone errors repeatedly. */
  stream.addEventListener("error", () => {
    state.streamOpen = false;
    if (fallbackTimer) return;
    fallbackTimer = setTimeout(() => {
      fallbackTimer = null;
      loadHealth({ applyRevisions: true });
    }, 3000);
  });
}

/* ---- routing ----------------------------------------------------------- */
function parseRoute() {
  const rawHash = location.hash.replace(/^#\/?/, "");
  const [depPath, depQuery = ""] = rawHash.split("?");
  if (depPath === "dependencies" || depPath.startsWith("dependencies/")) {
    const depParts = depPath.split("/").filter(Boolean);
    const params = new URLSearchParams(depQuery);
    const group = params.get("group") || "all";
    return {
      name: "dependencies",
      id: params.get("focus") || (depParts[1] ? decodeURIComponent(depParts[1]) : null),
      q: params.get("q") || "",
      group: DEP_GROUPS.some((g) => g.id === group) ? group : "all",
      repo: params.get("repo") || "",
      comp: params.get("comp") || "",
    };
  }
  const parts = rawHash.split("/").filter(Boolean);
  if (parts[0] === "tasks" && parts[1]) return { name: "task", id: decodeURIComponent(parts[1]) };
  if (parts[0] === "queue" && parts[1] && parts[2] === "runs" && parts[3]) {
    /* A run opened from a task: the Backlog stays the list beside it. */
    const tab = RUN_TABS.includes(parts[4]) ? parts[4] : "overview";
    return {
      name: "run", id: decodeURIComponent(parts[3]), tab,
      list: "queue", taskId: decodeURIComponent(parts[1]),
    };
  }
  if (parts[0] === "queue" && parts[1]) return { name: "queue", id: decodeURIComponent(parts[1]) };
  if (parts[0] === "queue") return { name: "queue", id: null };
  if (parts[0] === "stats") return { name: "stats", id: null };
  if (parts[0] === "settings") return { name: "settings", id: null };
  if (parts[0] === "questions") return { name: "questions", id: parts[1] ? decodeURIComponent(parts[1]) : null };
  if (parts[0] === "decisions") return { name: "decisions", id: null };
  if (parts[0] === "notifications") return { name: "notifications", id: null };
  if (parts[0] === "chat" && parts[1]) {
    const params = new URLSearchParams((parts[4] || "").split("?")[1] || "");
    const turn = Number(parts[3]), message = Number((parts[4] || "").split("?")[0]);
    const target = parts[2] === "message" && Number.isSafeInteger(turn) && turn >= 0 && Number.isSafeInteger(message) && message >= 0 && params.has("at") && params.has("text")
      ? { turn, message, at: params.get("at"), text: params.get("text") } : null;
    return { name: "talk", id: decodeURIComponent(parts[1]), target, inquiry: parts[2] === "inquiry" && parts[3] ? decodeURIComponent(parts[3]) : null };
  }
  if (parts[0] === "chat") return { name: "talks", id: null };
  if (parts[0] === "runs" && parts[1]) {
    const tab = RUN_TABS.includes(parts[2]) ? parts[2] : "overview";
    return { name: "run", id: decodeURIComponent(parts[1]), tab };
  }
  return { name: "runs", id: null };
}

/* ---- two-pane layout (wide screens) --------------------------------------
 * From SPLIT_QUERY up, Runs / Backlog / Chat keep their list on the left and
 * show the selected run / task / conversation on the right, so the next row
 * is one click away instead of a detail screen and a back button. The views
 * are the same ones a phone drills into; only which of them are visible at
 * once changes. What is displayed is still chosen by the hash alone:
 * applyRoute() reads it and a row click writes it. Nothing that loads data
 * may change the selection. */
const SPLIT_QUERY = "(min-width: 1080px)";
const splitMedia = typeof window.matchMedia === "function" ? window.matchMedia(SPLIT_QUERY) : null;

/* ---- resizable list column ------------------------------------------------
 * The width lives in --split-master on <main>, used by grid-template-columns in
 * app.css. The CSS clamp() owns the bounds, so a narrowing window never needs a
 * listener; only a value the operator confirmed (drag end, key) is persisted,
 * never a clamped one. SPLIT_MIN is the list's minimum, SPLIT_PREVIEW_MIN the
 * space the preview keeps: both are also in app.css's default (360px). */
const SPLIT_WIDTH_KEY = "magi-split-master";
const SPLIT_MIN = 360;
const SPLIT_PREVIEW_MIN = 480;
const SPLIT_STEP = 16;
const SPLIT_STEP_BIG = 64;

const splitDivider = (() => {
  let drag = null;   /* { id, startX, startWidth } while a pointer holds the bar */
  const main = () => $("main");
  const bar = () => $("split-divider");
  const master = () => ["view-runs", "view-queue", "view-talks"].map($).find((n) => n && !n.hidden) || null;
  const bounds = () => {
    const w = main().getBoundingClientRect().width;
    return { min: SPLIT_MIN, max: Math.max(SPLIT_MIN, Math.floor(w - SPLIT_PREVIEW_MIN)) };
  };
  const current = () => {
    const m = master();
    return m ? m.getBoundingClientRect().width : SPLIT_MIN;
  };
  const apply = (px) => {
    main().style.setProperty("--split-master", `clamp(${SPLIT_MIN}px, ${Math.round(px)}px, calc(100% - ${SPLIT_PREVIEW_MIN}px))`);
    sync();
  };
  const save = (px) => {
    try { localStorage.setItem(SPLIT_WIDTH_KEY, String(Math.round(px))); } catch (_) { /* private mode */ }
  };
  const sync = () => {
    const b = bar();
    const m = master();
    if (!b || b.hidden || !m) return;
    const { min, max } = bounds();
    setAttr(b, "aria-valuemin", min);
    setAttr(b, "aria-valuemax", max);
    setAttr(b, "aria-valuenow", Math.round(Math.min(max, Math.max(min, current()))));
    setAttr(b, "aria-controls", m.id);
  };
  const release = () => {
    if (!drag) return;
    const b = bar();
    try { b.releasePointerCapture(drag.id); } catch (_) { /* already gone */ }
    drag = null;
    b.removeAttribute("data-dragging");
    document.body.removeAttribute("data-split-dragging");
  };
  const finish = () => {
    if (!drag) return;
    const w = current();
    release();
    save(w);
    sync();
  };
  const restore = () => {
    try {
      const px = Number(localStorage.getItem(SPLIT_WIDTH_KEY));
      if (Number.isFinite(px) && px > 0) main().style.setProperty("--split-master", `clamp(${SPLIT_MIN}px, ${Math.round(px)}px, calc(100% - ${SPLIT_PREVIEW_MIN}px))`);
    } catch (_) { /* private mode */ }
  };
  const wireUp = () => {
    const b = bar();
    if (!b) return;
    restore();
    b.addEventListener("pointerdown", (e) => {
      if (drag || !e.isPrimary || (e.pointerType === "mouse" && e.button !== 0)) return;
      e.preventDefault();
      drag = { id: e.pointerId, startX: e.clientX, startWidth: current() };
      try { b.setPointerCapture(e.pointerId); } catch (_) { /* synthetic pointer */ }
      b.setAttribute("data-dragging", "");
      document.body.setAttribute("data-split-dragging", "");
    });
    b.addEventListener("pointermove", (e) => {
      if (!drag || e.pointerId !== drag.id) return;
      const { min, max } = bounds();
      apply(Math.min(max, Math.max(min, drag.startWidth + e.clientX - drag.startX)));
    });
    for (const type of ["pointerup", "pointercancel", "lostpointercapture"]) b.addEventListener(type, finish);
    b.addEventListener("keydown", (e) => {
      const { min, max } = bounds();
      const step = e.shiftKey ? SPLIT_STEP_BIG : SPLIT_STEP;
      let next = null;
      if (e.key === "ArrowLeft") next = current() - step;
      else if (e.key === "ArrowRight") next = current() + step;
      else if (e.key === "Home") next = min;
      else if (e.key === "End") next = max;
      if (next === null) return;
      e.preventDefault();
      next = Math.min(max, Math.max(min, next));
      apply(next);
      save(next);
    });
    b.addEventListener("dblclick", () => {
      main().style.removeProperty("--split-master");
      try { localStorage.removeItem(SPLIT_WIDTH_KEY); } catch (_) { /* private mode */ }
      sync();
    });
  };
  return { wireUp, sync, release };
})();

/* Which list and which detail a route puts on screen in the two-pane layout,
   or null when the route is not a master/detail one or the screen is narrow.
   `#/queue/<id>` is a deep link to a task: a phone scrolls to its card, a wide
   screen previews it. */
function splitPanes(route, wide) {
  if (!wide) return null;
  switch (route.name) {
    case "runs": return { list: "runs", detail: null };
    case "run": return { list: route.list || "runs", detail: "run" };
    case "queue": return { list: "queue", detail: route.id ? "task" : null };
    case "task": return { list: "queue", detail: "task" };
    case "talks": return { list: "talks", detail: null };
    case "talk": return { list: "talks", detail: "talk" };
    default: return null;
  }
}

/* The selection is derived from the route every time, never stored: a row is
   current when the hash names it. Safe to call from any render, because it
   touches highlights only. */
function markSelected() {
  const route = state.route;
  const selected = {
    runId: route.name === "run" ? route.id : null,
    taskId: route.name === "run" ? route.taskId || null
      : route.name === "task" || route.name === "queue" ? route.id : null,
    talkId: route.name === "talk" ? route.id : null,
  };
  const mark = (selector, key, id) => {
    for (const card of document.querySelectorAll(selector)) {
      setAttr(card, "aria-current", id && card.dataset[key] === id ? "true" : null);
    }
  };
  mark("#view-runs .card[data-run-id]", "runId", selected.runId);
  mark("#view-queue .card[data-task-id]", "taskId", selected.taskId);
  mark("#view-talks .card[data-talk-id]", "talkId", selected.talkId);
}

function applyRoute() {
  const prevRoute = state.route;
  const route = parseRoute();
  const changed = route.name !== prevRoute.name || route.id !== prevRoute.id || route.inquiry !== prevRoute.inquiry;
  const depParamsChanged = route.name === "dependencies" && (
    prevRoute.name !== "dependencies"
    || route.id !== prevRoute.id
    || route.q !== prevRoute.q
    || route.group !== prevRoute.group
    || route.repo !== prevRoute.repo
    || route.comp !== prevRoute.comp
  );
  if (changed) {
    cancelDetailSections();
    cancelTalkPosition();
  }
  const targetChanged = JSON.stringify(route.target || null) !== JSON.stringify(state.route.target || null);
  if (changed || targetChanged) {
    cancelTalkPosition();
    talkSearchFocus = route.target ? { target: route.target, placed: false, released: false } : null;
    if (route.name === "talk") state.openingTalk = true;
  }
  state.route = route;

  const split = splitPanes(route, Boolean(splitMedia && splitMedia.matches));
  const listShown = (name) => (split ? split.list === name : route.name === name);
  const detailShown = (name) => (split ? split.detail === name : route.name === name);
  show($("view-runs"), listShown("runs"));
  show($("view-run"), detailShown("run"));
  show($("view-queue"), listShown("queue"));
  show($("view-dependencies"), route.name === "dependencies");
  show($("view-task"), detailShown("task"));
  show($("view-stats"), route.name === "stats");
  show($("view-settings"), route.name === "settings");
  show($("view-decisions"), route.name === "decisions");
  show($("view-questions"), route.name === "questions");
  show($("view-notifications"), route.name === "notifications");
  show($("view-talks"), listShown("talks"));
  show($("view-talk"), detailShown("talk"));
  show($("split-empty"), Boolean(split) && !split.detail);
  setAttr($("main"), "data-split", split ? "1" : null);
  setAttr(document.body, "data-split", split ? "1" : null);
  show($("split-divider"), Boolean(split));
  if (!split) splitDivider.release();
  else splitDivider.sync();

  /* The fab is the only entry point into Resume / Fold / Delete, so it must
     not survive a navigation away from the run it belongs to — nor stay
     around to be tapped from another screen. */
  show($("run-actions-fab"), route.name === "run");
  if (route.name !== "run") closeRunActions();
  /* Same for the task detail's own fab. */
  show($("task-actions-fab"), route.name === "task");
  if (route.name !== "task") closeTaskActions();

  const section = route.name === "run" ? route.list || "runs"
    : route.name === "task" ? "queue"
    : route.name === "talk" ? "talks"
    : route.name;
  for (const link of document.querySelectorAll("[data-nav]")) {
    setAttr(link, "aria-current", link.dataset.nav === section ? "page" : null);
  }

  if (route.name === "run") {
    applyRunTab();
    if (state.detail.id !== route.id) loadRun(route.id);
  } else {
    state.detail = { id: null, run: null, report: null, reportView: null };
  }

  const taskId = route.name === "task" || (split && split.detail === "task") ? route.id : null;
  if (taskId) {
    if (state.taskDetail.id !== taskId) loadTask(taskId);
  } else {
    state.taskDetail = { id: null, task: null, error: null };
  }

  /* A conversation that is not on screen is dropped so the next one cannot
     flash the previous transcript first. The in-flight turn is deliberately
     not cancelled: it is running on the server either way, and coming back
     to the conversation re-reads it. */
  if (route.name === "talk") {
    if (changed) state.openingTalk = true;
    if (state.talkDetail.id !== route.id) {
      resetTalkAttachments(route.id);
      state.talkDetail = talkShell(route.id, (state.talks || []).find((t) => t.id === route.id));
      loadTalk(route.id);
    }
    renderTalk();
  } else if (state.talkDetail.id) {
    resetTalkAttachments(null);
    state.talkDetail = { id: null, talk: null, roster: [], personas: [] };
  }

  /* In the two-pane layout the page itself never scrolls: a new detail starts
     at the top of its own pane and the list keeps its place. */
  if (changed && split) {
    const pane = split.detail ? $(`view-${split.detail}`) : null;
    if (pane) pane.scrollTop = 0;
  } else if (changed && !(route.name === "dependencies" && prevRoute.name === "dependencies" && splitMedia && splitMedia.matches)) {
    window.scrollTo({ top: 0 });
  }
  markSelected();
  /* The operator arrived to answer one specific thing, so the caret goes on
     it rather than on the top of the document. */
  if (changed) {
    questionFocus = route.name === "questions" ? route.id : null;
    if (questionFocus) consumeQuestionFocus();
    else if (route.name === "questions") focusFirstAsk();
  }
  /* A `#/queue/<id>` hash (a card permalink or an old bookmark) names the
     card it is about; land on it the same way a single-hit search does, rather than leaving
     the operator to scroll the whole Backlog by hand. Queued rather than
     jumped to directly, since the Backlog may still be loading or mid a
     stale search - see consumeQueueFocus(), which renderQueue() calls on
     every pass and which is the thing that actually retries. */
  if (changed && !(route.name === "queue" && route.id)) {
    state.queueFocus = null;
    state.queueFocusMissing = null;
    show($("queue-focus-status"), false);
  }
  if (changed && route.name === "queue" && route.id) {
    state.queueFocus = route.id;
    renderQueue();
  }
  if (route.name === "dependencies") {
    syncDependenciesToolbar(depRouteParams(route));
    if (dependenciesState.loaded) renderDependencies({ force: depParamsChanged });
    if (prevRoute.name !== "dependencies" || !dependenciesState.loaded) {
      loadDependencies({ background: dependenciesState.loaded });
    }
  }
  /* Fetched on arrival rather than at boot - see state.stats's own comment -
     so every visit re-reads the current numbers even if nothing changed on
     the stream since the last visit. */
  if (changed && route.name === "stats") loadStats();
  if (changed && route.name === "settings") loadSettings();
  if (changed && route.name === "decisions") loadDecisions();
  if (changed) loadInquiry(route.name === "talk" ? route.id : null, route.inquiry || null);
  renderTitle();
}

/* Crossing the breakpoint only re-lays the screen out. applyRoute() reads the
   same hash, so the same item stays selected and nothing is navigated. */
if (splitMedia) {
  const relayout = () => applyRoute();
  if (typeof splitMedia.addEventListener === "function") splitMedia.addEventListener("change", relayout);
  else if (typeof splitMedia.addListener === "function") splitMedia.addListener(relayout);
}

/* ---- settings -----------------------------------------------------------
 * GET /api/settings is the effective layered config; PUT /api/settings/roles
 * writes the machine file only. `draft` holds unsaved edits per role key, so a
 * reload from the server never throws away what the operator is arranging. */
const settingsState = { data: null, draft: {}, countDraft: {}, busy: false, loading: false, repo: null, repositories: [], request: 0, message: null };

const settingsDirty = () => Object.keys(settingsState.draft).length + Object.keys(settingsState.countDraft).length > 0;

async function putJson(url, body) {
  return request(url, {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  }).then((r) => r.json());
}

const settingsUrl = (url) => settingsState.repo ? `${url}?repo=${encodeURIComponent(settingsState.repo)}` : url;

async function loadSettings() {
  loadAvatarSettings();
  getJson("/api/magi-icon").then((value) => { magiIconState.avatar = value.avatar; renderSettings(); }).catch(() => {});
  if (settingsState.busy) return;
  const sequence = ++settingsState.request;
  settingsState.loading = true;
  renderSettings();
  try {
    const data = await getJson(settingsUrl(API.settings));
    if (sequence !== settingsState.request) return;
    settingsState.data = data;
    settingsState.repo = data.repo;
    settingsState.repositories = data.repositories || [];
    settingsState.message = null;
    ok();
  } catch (e) {
    if (sequence !== settingsState.request) return;
    settingsState.data = null;
    settingsState.message = { bad: true, text: `Could not load settings: ${e.message}` };
  } finally {
    if (sequence === settingsState.request) {
      settingsState.loading = false;
      renderSettings();
    }
  }
}

function renderSettingsContext() {
  const select = el("select", { id: "settings-repo", disabled: settingsState.loading || settingsState.busy },
    settingsState.repositories.map((r) => el("option", { value: r.path, text: `${r.name} — ${r.path}` })));
  select.value = settingsState.repo || "";
  select.addEventListener("change", () => {
    if (settingsDirty() && !window.confirm("Discard unsaved machine settings and change repository context?")) {
      select.value = settingsState.repo;
      return;
    }
    settingsState.repo = select.value;
    settingsState.data = null;
    settingsState.draft = {};
    settingsState.countDraft = {};
    loadSettings();
  });
  const machine = settingsState.data?.machine;
  $("settings-context").replaceChildren(
    el("label", { class: "set-context", for: "settings-repo" }, "As seen from repository", select),
    ...(machine ? [el("p", { class: "set-note", text: machine.path
      ? `Changes are saved to the machine config (${machine.path}), which applies to every repository on this machine; comments and other settings in it are kept. The repository's own magi.toml is never written.`
      : machine.unavailable })] : []));
}

function settingsOverride(item) {
  if (item.source !== "repo") return null;
  return el("span", { class: "set-override" },
    el("span", { class: "tag", "data-tone": "rust", text: "Repository override" }),
    el("span", { class: "set-meta", text: `The machine value is shadowed for this repository.${item.machine_value != null ? ` Machine value: ${JSON.stringify(item.machine_value)}.` : " No machine value is declared."}` }));
}

function settingsIds(role) {
  return settingsState.draft[role.key] ?? role.configured;
}

function settingsMove(role, from, to) {
  const ids = [...settingsIds(role)];
  if (to < 0 || to >= ids.length) return;
  ids.splice(to, 0, ids.splice(from, 1)[0]);
  settingsState.draft[role.key] = ids;
  renderSettings();
}

function settingsSet(role, ids) {
  settingsState.draft[role.key] = ids;
  settingsState.message = null;
  renderSettings();
}

async function saveSettings() {
  const d = settingsState.data;
  if (!d || settingsState.busy || settingsState.loading || !settingsDirty()) return;
  settingsState.busy = true;
  settingsState.message = null;
  renderSettings();
  const sent = { ...settingsState.draft };
  const sentCounts = { ...settingsState.countDraft };
  try {
    // A count is sent as typed; the server says why a bad one is refused.
    const counts = {};
    for (const [k, v] of Object.entries(sentCounts)) counts[k] = v.trim() === "" ? null : Number(v);
    settingsState.data = await putJson(settingsUrl(API.settingsRoles), {
      revision: d.revision,
      roles: sent,
      counts,
    });
    // Edits made while the save was in flight were not sent; keep them.
    for (const k of Object.keys(sent)) {
      if (settingsState.draft[k] === sent[k]) delete settingsState.draft[k];
    }
    for (const k of Object.keys(sentCounts)) {
      if (settingsState.countDraft[k] === sentCounts[k]) delete settingsState.countDraft[k];
    }
    settingsState.message = {
      bad: false,
      text: "Saved to the machine config. Runs started from now on use it; runs already in flight keep the settings they started with.",
    };
  } catch (e) {
    settingsState.message = { bad: true, text: `Not saved: ${e.message}` };
  }
  settingsState.busy = false;
  renderSettings();
}

function settingsCountHint(c, n) {
  if (c.roster_len == null || !Number.isInteger(n)) return "";
  if (n === 0) return "0 seats: the design stage is skipped.";
  if (n > c.roster_len) return `${n} seats, no backups (some agents fill more than one seat).`;
  const m = c.roster_len - n;
  return `${n} seat${n === 1 ? "" : "s"}, ${m} backup${m === 1 ? "" : "s"} (agents beyond the seats take over when a seat's agent fails).`;
}

function renderSettingsCount(role) {
  const c = role.count;
  if (!c) return null;
  const locked = !c.editable;
  const draft = settingsState.countDraft[role.key];
  const text = draft ?? String(c.value);
  const input = el("input", {
    type: "number", step: "1", min: String(c.min), inputmode: "numeric",
    id: `set-count-${role.key}`, value: text, disabled: locked, "aria-label": `Seat count for ${role.key}`,
  });
  input.addEventListener("input", () => {
    if (input.value === String(c.value)) delete settingsState.countDraft[role.key];
    else settingsState.countDraft[role.key] = input.value;
    settingsState.message = null;
    renderSettings();
    // The view is rebuilt on every edit; keep the operator typing.
    document.getElementById(`set-count-${role.key}`)?.focus();
  });
  const origin = c.source === "default"
    ? "built-in default"
    : `set in the ${c.source} config (${c.source_path})`;
  const hint = settingsCountHint(c, Number(text));
  return el("div", { class: "set-add" },
    el("label", { class: "set-meta" }, `Seats (graph.${c.file_key}, min ${c.min}): `, input),
    el("span", { class: "set-meta", text: `${origin}${draft !== undefined ? " \u2014 unsaved change" : ""}` }),
    settingsOverride(c),
    locked && c.locked_reason ? el("span", { class: "set-meta", text: c.locked_reason }) : null,
    hint ? el("span", { class: "set-meta", text: hint }) : null);
}

function renderSettingsRole(d, role) {
  const ids = settingsIds(role);
  const dirty = role.key in settingsState.draft;
  const locked = !role.editable;
  const origin = role.source === "default"
    ? "not set anywhere (built-in default)"
    : `set in the ${role.source} config (${role.source_path})`;
  const seats = role.seats.length
    ? `A run now fills its seats with: ${role.seats.join(", ")}.`
    : role.seats_error ? `Cannot resolve seats: ${role.seats_error}` : "";
  const emptyText = {
    advisors: "No seats named; the judge roster is used.",
    fixer: "No fixer named; the winner's own implementer applies the findings.",
    synthesizer: "No synthesizer named; the default agent pick order is used.",
    chatter: "No chatter named; the default agent pick order is used.",
    conductor: "No conductor named; the default agent pick order is used.",
    language_judge: "No language judge named; built-in heuristics decide and no agent is spawned.",
    dupes_judge: "No duplicate judge named; chatter is used, including its default agent selection.",
  };
  const explicitEmptyChain = !dirty && role.chain && role.source !== "default" && !role.fallback;
  const emptyMessage = explicitEmptyChain
    ? "Empty fallback chain; the default agent pick order is used."
    : emptyText[role.key] || "No seats named; the whole roster rotates through.";
  const defined = d.agents.map((a) => a.id);
  const addable = defined.filter((id) => !ids.includes(id) || !role.chain);
  const select = el("select", { "aria-label": `Add an agent to ${role.key}` },
    el("option", { value: "" }, "Add agent…"),
    addable.map((id) => el("option", { value: id }, id)));
  select.addEventListener("change", () => {
    if (select.value) settingsSet(role, [...ids, select.value]);
  });
  return el("div", { class: "panel set-role" },
    el("h2", { text: role.key }),
    settingsOverride(role),
    el("p", { class: "set-meta" }, origin,
      role.fallback ? ` \u2014 unset, so it falls back to ${role.fallback}` : "",
      dirty ? " \u2014 unsaved change" : ""),
    locked && el("p", { class: "set-meta", text: role.locked_reason }),
    renderSettingsCount(role),
    ids.length
      ? el("ol", { class: "set-seats" }, ids.map((id, i) => el("li", { class: "set-seat" },
          el("span", { class: "set-seat-id", text: id }),
          el("button", { class: "btn btn-quiet", type: "button", disabled: locked || i === 0, "aria-label": `Move ${id} up`, onclick: () => settingsMove(role, i, i - 1) }, "\u2191"),
          el("button", { class: "btn btn-quiet", type: "button", disabled: locked || i === ids.length - 1, "aria-label": `Move ${id} down`, onclick: () => settingsMove(role, i, i + 1) }, "\u2193"),
          el("button", { class: "btn btn-quiet", type: "button", disabled: locked, "aria-label": `Remove ${id}`, onclick: () => settingsSet(role, ids.filter((_, j) => j !== i)) }, "\u00d7"))))
      : el("p", { class: "set-meta", text: emptyMessage }),
    !locked && el("div", { class: "set-add" }, select,
      ids.length ? el("button", { class: "btn btn-quiet", type: "button", onclick: () => settingsSet(role, []) }, "Reset to default") : null),
    role.skipped.length ? el("p", { class: "set-meta", text: `Cannot run here (not in the roster or not installed): ${role.skipped.join(", ")}.` }) : null,
    seats && el("p", { class: "set-meta", text: seats }));
}

// Kept separately so repository switches and failed saves retain the selection.
const magiIconState = { avatar: "", draft: "", busy: false, message: "" };

async function chooseMagiIcon(file, editor = magiIconState) {
  if (!file || editor.busy) return;
  editor.busy = true;
  editor.message = "Preparing preview…";
  renderSettings();
  let url;
  try {
    if (!["image/png", "image/jpeg", "image/gif", "image/webp"].includes(file.type)) throw new Error("Choose a PNG, JPEG, GIF or WebP image.");
    url = URL.createObjectURL(file);
    const image = new Image();
    image.src = url;
    await image.decode();
    const canvas = document.createElement("canvas");
    let icon;
    for (let edge = 384; edge >= 48; edge = Math.floor(edge * 0.75)) {
      const scale = Math.min(1, edge / Math.max(image.width, image.height));
      canvas.width = Math.max(1, Math.round(image.width * scale));
      canvas.height = Math.max(1, Math.round(image.height * scale));
      canvas.getContext("2d").drawImage(image, 0, 0, canvas.width, canvas.height);
      icon = canvas.toDataURL("image/png");
      if (icon.length <= 256 * 1024) break;
    }
    if (icon.length > 256 * 1024) throw new Error("The resized image exceeds 256 KiB. Choose a simpler image.");
    editor.draft = icon;
    editor.message = "Preview ready. Save to apply.";
  } catch (error) { editor.message = error.message; }
  finally { if (url) URL.revokeObjectURL(url); editor.busy = false; renderSettings(); }
}

async function saveMagiIcon(reset = false) {
  magiIconState.busy = true;
  renderSettings();
  try {
    const result = reset
      ? await request("/api/magi-icon", { method: "DELETE" }).then((r) => r.json())
      : await putJson("/api/magi-icon", { icon: magiIconState.draft });
    magiIconState.avatar = result.avatar;
    magiIconState.draft = "";
    magiIconState.message = reset ? "Built-in MAGI icon restored." : "MAGI icon saved.";
    if (state.talkDetail.talk) { state.talkDetail.talk.magi_avatar = result.avatar; renderTalk(); }
  } catch (error) { magiIconState.message = `Could not save: ${error.message}`; }
  finally { magiIconState.busy = false; renderSettings(); }
}

function renderMagiIconSettings() {
  const picker = el("input", { type: "file", accept: "image/png,image/jpeg,image/gif,image/webp", "aria-label": "Choose MAGI icon", disabled: magiIconState.busy });
  picker.addEventListener("change", () => chooseMagiIcon(picker.files[0]));
  return el("section", { class: "panel magi-icon-settings" },
    el("h2", { text: "MAGI sender icon" }),
    el("p", { text: "Used for automatic messages in every conversation. Choose an image, preview it, then save. Images are resized; maximum 256 KiB." }),
    el("img", { class: "magi-icon-preview", src: magiIconState.draft || magiIconState.avatar || "/avatars/magi?v=default", alt: "MAGI icon preview" }),
    picker,
    el("div", { class: "set-actions" },
      el("button", { class: "btn btn-gold", type: "button", text: "Save MAGI icon", disabled: !magiIconState.draft || magiIconState.busy, onclick: () => saveMagiIcon() }),
      el("button", { class: "btn btn-quiet", type: "button", text: "Reset to built-in", disabled: magiIconState.busy, onclick: () => saveMagiIcon(true) })),
    el("p", { role: "status", text: magiIconState.message }));
}

// Each target owns its draft; asynchronous preview/save always captures that target.
const avatarEditors = new Map();
let avatarCatalog = { operator: "/avatars/operator.svg?v=default", personas: [] };
let avatarTarget = "operator";
let avatarRequest = 0;
function avatarEditor() {
  if (!avatarEditors.has(avatarTarget)) avatarEditors.set(avatarTarget, { draft: "", busy: false, message: "" });
  return avatarEditors.get(avatarTarget);
}
async function loadAvatarSettings() {
  const sequence = ++avatarRequest;
  try {
    const catalog = await getJson(settingsUrl("/api/avatar-settings"));
    if (sequence !== avatarRequest) return;
    avatarCatalog = catalog;
    renderSettings();
  } catch (error) {
    if (sequence === avatarRequest) { avatarEditor().message = `Could not load avatars: ${error.message}`; renderSettings(); }
  }
}
async function saveAvatar(mode) {
  const target = avatarTarget;
  const editor = avatarEditor();
  editor.busy = true;
  renderSettings();
  const params = new URLSearchParams();
  if (target !== "operator") params.set("persona", target.slice(8));
  if (mode === "inherit") params.set("inherit", "1");
  const url = `/api/avatar-settings?${params}`;
  try {
    if (mode === "save") await putJson(url, { icon: editor.draft });
    else await request(url, { method: "DELETE" });
    editor.draft = "";
    talkChoices.clear();
    lastPersonas = [];
    await loadAvatarSettings();
    await loadTalks();
    if (state.talkDetail.id) await loadTalk(state.talkDetail.id, { background: true });
    editor.message = mode === "save" ? "Avatar saved." : mode === "inherit" ? "Configuration image restored." : "Built-in avatar restored.";
  } catch (error) { editor.message = `Could not save: ${error.message}`; }
  finally { editor.busy = false; renderSettings(); }
}
function avatarStatusLabel(persona) {
  const label = persona.override_state === "custom" ? "custom"
    : persona.override_state === "builtin" ? "built-in locked"
    : persona.has_config_icon ? "repo icon" : "built-in (inherit)";
  return `[${label}]${persona.is_orphan ? " [orphan]" : ""}`;
}
function renderAvatarSettings() {
  const editor = avatarEditor();
  const choices = [{ id: "operator", name: "Your avatar" }, ...avatarCatalog.personas.map((p) => ({ id: `persona:${p.id}`, name: `Persona: ${p.name} (${p.id}) ${avatarStatusLabel(p)}` }))];
  if (!choices.some((p) => p.id === avatarTarget)) choices.push({ id: avatarTarget, name: avatarTarget });
  const select = el("select", { id: "avatar-target", onchange: (event) => { avatarTarget = event.target.value; renderSettings(); } },
    choices.map((p) => el("option", { value: p.id, text: p.name })));
  select.value = avatarTarget;
  const persona = avatarCatalog.personas.find((p) => `persona:${p.id}` === avatarTarget);
  const current = avatarTarget === "operator" ? avatarCatalog.operator : persona?.avatar;
  const status = !persona ? "" : persona.override_state === "custom" ? "Custom image override saved."
    : persona.override_state === "builtin" ? "Locked to built-in avatar; configuration image ignored."
    : persona.has_config_icon ? "Inherits repository configuration image; built-in avatar if unavailable."
    : "Inherits built-in avatar.";
  const picker = el("input", { type: "file", accept: "image/png,image/jpeg,image/gif,image/webp", "aria-label": "Choose avatar image", disabled: editor.busy });
  picker.addEventListener("change", () => chooseMagiIcon(picker.files[0], editor));
  const preview = avatarImg("magi-icon-preview");
  preview.alt = "Avatar preview";
  const fallback = avatarTarget === "operator" ? "/avatars/operator.svg?v=default"
    : `/avatars/persona?persona=${encodeURIComponent(avatarTarget.slice(8))}${settingsState.repo ? `&repo=${encodeURIComponent(settingsState.repo)}` : ""}`;
  setAvatar(preview, editor.draft || current || fallback);
  return el("section", { class: "panel magi-icon-settings avatar-settings" },
    el("h2", { text: "Your avatar and persona avatars" }),
    el("p", { text: "Display only. A persona change applies to the same ID in every repository and existing conversation. Saved images override configuration images. Reset uses the built-in avatar; Use configuration removes the override. Images are resized; maximum 256 KiB." }),
    el("label", { for: "avatar-target", text: "Avatar to edit" }), select,
    el("p", { role: "status", text: status + (persona?.is_orphan ? " Persona no longer in this repository; saved override retained." : "") }),
    preview, picker,
    el("div", { class: "set-actions" },
      el("button", { class: "btn btn-gold", type: "button", text: "Save avatar", disabled: editor.busy || !editor.draft, onclick: () => saveAvatar("save") }),
      el("button", { class: "btn btn-quiet", type: "button", text: "Reset to built-in", disabled: editor.busy, onclick: () => saveAvatar("reset") }),
      avatarTarget !== "operator" && el("button", { class: "btn btn-quiet", type: "button", text: "Use configuration", disabled: editor.busy, onclick: () => saveAvatar("inherit") })),
    el("p", { role: "status", text: editor.message }));
}

function renderSettings() {
  renderSettingsContext();
  const d = settingsState.data;
  const body = $("settings-body");
  // Retain the rendered settings during refresh; Loading is only for first use.
  // The retained controls hold stale closures, so they are inert until the
  // refresh lands and renderSettings rebuilds them.
  body.toggleAttribute("inert", !!(d && settingsState.loading));
  if (d && settingsState.loading) return;
  clear(body);
  const banner = $("settings-error");
  const msg = settingsState.message;
  if (!d) {
    body.append(renderMagiIconSettings(), renderAvatarSettings());
    setText($("settings-sub"), settingsState.loading ? "Loading…" : `As seen from ${settingsState.repo || "the default repository"}`);
    setText($("settings-error-text"), msg ? msg.text : "Settings could not be loaded.");
    show(banner, !settingsState.loading);
    return;
  }
  setText($("settings-sub"), `As seen from ${d.repo}`);
  if (d.error) {
    body.append(renderMagiIconSettings(), renderAvatarSettings());
    setText($("settings-error-text"),
      `The repository config could not be loaded: ${d.error.message}${d.error.path ? ` (${d.error.path})` : ""}`);
    show(banner, true);
    return;
  }
  if (msg && msg.bad) {
    setText($("settings-error-text"), msg.text);
    show(banner, true);
  } else {
    show(banner, false);
  }
  const dirty = settingsDirty();
  body.append(
    renderMagiIconSettings(), renderAvatarSettings(),
    el("p", { class: "set-note", text: "A change applies to runs started after it is saved. Runs already in flight keep the settings they started with." }),
    ...d.roles.map((r) => renderSettingsRole(d, r)),
    el("div", { class: "set-actions" },
      el("button", { class: "btn btn-gold", type: "button", disabled: !dirty || settingsState.busy, onclick: saveSettings }, settingsState.busy ? "Saving…" : "Save"),
      dirty && el("button", { class: "btn btn-quiet", type: "button", disabled: settingsState.busy, onclick: () => { settingsState.draft = {}; settingsState.countDraft = {}; renderSettings(); } }, "Discard changes"),
      msg && !msg.bad && el("span", { class: "set-meta", role: "status", text: msg.text })),
    el("div", { class: "panel" },
      el("h2", { text: "Agents" }),
      el("table", { class: "set-agents" },
        el("thead", null, el("tr", null, ["id", "kind", "model", "defined in"].map((h) => el("th", { text: h })))),
        el("tbody", null, d.agents.map((a) => el("tr", null,
          el("td", { text: a.id }), el("td", { text: a.kind }), el("td", { text: a.model || "\u2014" }),
          el("td", { text: a.source === "detected" ? "found on PATH (not written anywhere)" : `${a.source}: ${a.source_path}` })))))));
}

/* ---- task detail --------------------------------------------------------
 * Everything here comes from GET /api/queue/{id}: the server reads every run
 * in Task.runs and says what kind of attempt each was and how it ended, so
 * this only lays it out. */
const taskDetailRequests = new Map();
function nextTaskRequest(id) {
  const request = (taskDetailRequests.get(id) || 0) + 1;
  taskDetailRequests.set(id, request);
  return request;
}

function taskShell(id, summary) {
  return {
    id,
    task: summary ? { ...summary, isShell: true } : null,
    error: null,
  };
}

async function loadTask(id, { background = false } = {}) {
  const req = nextTaskRequest(id);
  if (state.taskDetail.id !== id) {
    state.taskDetail = taskShell(id, (state.queue || []).find(t => t.id === id));
  }
  const detail = state.taskDetail;
  const retry = () => loadTask(id, { background: true });
  renderTask();
  sectionNotice("task-meta", "task-core-state", "Loading task…", null, { pending: true, snapshot: Boolean(detail.task && !detail.task.isShell) });
  const core = sectionRequest(`task:${id}:core`, `${API.task(id)}/core`, task => {
    if (state.taskDetail !== detail) return;
    if (!detail.task || detail.task.isShell || detail.task.coreOnly) detail.task = { ...task, coreOnly: true };
    sectionNotice("task-meta", "task-core-state", "");
    renderTask();
  }, error => {
    if (state.taskDetail === detail) sectionNotice("task-meta", "task-core-state", `Task: ${error.message}`, retry);
  }, false, background);
  sectionNotice("task-attempts-count", "task-history-state", "Loading history and dependencies…", null, { pending: true, snapshot: Boolean(detail.task && !detail.task.coreOnly && !detail.task.isShell) });
  const history = sectionRequest(`task:${id}:history`, API.task(id), task => {
    if (state.taskDetail !== detail) return;
    detail.task = task;
    detail.error = null;
    sectionNotice("task-attempts-count", "task-history-state", "");
    renderTask();
  }, error => {
    if (state.taskDetail === detail) {
      detail.error = error.message;
      renderTaskActions(null);
      sectionNotice("task-attempts-count", "task-history-state", `History and dependencies: ${error.message}`, retry);
    }
  }, false, background);
  await Promise.allSettled([core, history]);
}

function renderTask() {
  const { id, task, error } = state.taskDetail;
  setAttr($("view-task"), "data-task-id", task ? task.id : null);
  const head = $("task-status");
  renderTaskCompletions(task && !task.isShell ? task : null);
  clear(head);
  if (!task || task.isShell) {
    const summary = (state.queue || []).find((t) => t.id === id);
    if (summary) {
      const status = String(summary.status_str || summary.status || "");
      head.append(chip(status, TASK_STATUS));
      if (summary.immediate === true) head.append(immediateTag());
      if (summary.urgent === true) head.append(urgentTag());
      setText($("task-h"), summary.title || shortId(summary.id));
      const repoName = typeof summary.repo === "string" ? summary.repo.split(/[\\/]/).filter(Boolean).pop() : "";
      const metaBits = [
        shortId(summary.id),
        summary.source_label,
        repoName,
        summary.solo ? "solo" : "",
      ].filter(Boolean);
      setText($("task-meta"), metaBits.join(" · "));
      const adm = taskAdmissionSummary(summary);
      setText($("task-admission"), adm ? adm.label : "");
      setAttr($("task-admission"), "data-state", adm ? adm.state : null);
      show($("task-admission"), Boolean(adm));
    } else {
      setText($("task-h"), error ? `Task ${shortId(id || "")} could not be loaded` : "Loading task\u2026");
      setText($("task-meta"), error || "");
      setText($("task-admission"), "");
      setAttr($("task-admission"), "data-state", null);
      show($("task-admission"), false);
    }
    show($("task-why-panel"), false);
    renderTaskBlockers(null, $("task-blockers"));
    renderTaskFollowup(null);
    clear($("task-instruction"));
    delete $("task-instruction").dataset.forTask;
    clear($("task-runs"));
    delete $("task-runs").dataset.signature;
    clear($("task-flow"));
    setText($("task-flow-summary"), "");
    setText($("task-attempts-count"), "");
    renderTaskActions(null);
    if (!task) return;
    if (task.isShell) return;
  }
  const status = String(task.status_str || task.status || "");
  head.append(chip(status, TASK_STATUS));
  if (task.immediate === true) head.append(immediateTag());
  if (task.urgent === true) head.append(urgentTag());
  setText($("task-h"), task.title || shortId(task.id));
  const repoName = typeof task.repo === "string" ? task.repo.split(/[\\/]/).filter(Boolean).pop() : "";
  const spent = Number(task.attempts) || 0;
  const metaBits = [
    shortId(task.id),
    task.source_label,
    repoName,
    task.solo ? "solo" : "",
    task.coreOnly ? `${spent} attempts used` : `${spent} of ${task.max_attempts} attempts used`,
  ].filter(Boolean);
  const metaKids = [];
  metaBits.forEach((bit, i) => {
    if (i > 0) metaKids.push(" \u00b7 ");
    const link = bit === task.source_label ? sourceLinkOf(task) : null;
    metaKids.push(link ? el("a", { href: link.href, text: bit }) : referenceText(bit));
  });
  $("task-meta").replaceChildren(...metaKids);
  setAttr($("task-meta"), "title", task.id);
  const adm = task.admission && task.admission.label ? task.admission : null;
  const showAdm = Boolean(adm && (task.immediate === true || adm.reservation_lane || adm.blocker));
  setText($("task-admission"), showAdm ? adm.label : "");
  setAttr($("task-admission"), "data-state", showAdm ? adm.state : null);
  show($("task-admission"), showAdm);

  const noteBits = [(TASK_STATUS[status] || {}).note,
    status === "blocked" && task.block_reason ? `Dependency reason: ${task.block_reason}` : "",
    task.hold_reason ? `Hold reason: ${task.hold_reason}` : "",
    ...(task.reassignments || []).map((r) => `Repository reassigned: ${r.from} → ${r.to} (${r.at}, ${r.actor}). Earlier runs remain historical.`),
    status === "parked" ? task.park_reason : ""].filter(Boolean);
  linkify($("task-note"), noteBits.join(" "), { replace: true });
  show($("task-note"), noteBits.length > 0);
  linkify($("task-error"), task.last_error || "", { replace: true });
  show($("task-error"), Boolean(task.last_error));
  show($("task-why-panel"), noteBits.length > 0 || Boolean(task.last_error));
  renderTaskBlockers(task, $("task-blockers"));

  const box = $("task-instruction");
  const stamp = `${task.id}:${task.instruction_md || task.instruction || ""}`;
  if (box.dataset.forTask !== stamp) {
    box.dataset.forTask = stamp;
    renderMd(box, task.instruction_md);
  }
  renderTaskActions(task.coreOnly || error ? null : task);
  if (task.coreOnly) {
    clear($("task-runs"));
    delete $("task-runs").dataset.signature;
    clear($("task-flow"));
    setText($("task-flow-summary"), "");
    setText($("task-attempts-count"), "");
    return;
  }

  const history = Array.isArray(task.history) ? task.history : [];
  const passesTotal = Number(task.passes_total) || history.length;
  const runsDistinct = Number(task.runs_distinct) || history.length;
  /* Passes over runs are history; attempts used is a separate number. */
  setText($("task-attempts-count"), history.length
    ? `${plural(passesTotal, "pass", "passes")} over ${plural(runsDistinct, "run", "runs")} \u00b7 ${spent} of ${task.max_attempts} attempts used`
    : "");
  setText($("task-attempts-note"), `${task.attempts_note || ""} (${task.attempt_limit != null ? `Task limit: ${task.max_attempts}.` : `Budget shown is the default of ${task.max_attempts}; a loop started with a different limit uses its own.`})`);
  const unreadable = Number(task.runs_unreadable) || 0;
  setText($("task-unreadable"), unreadable
    ? `${unreadable} of these runs could not be read by this build and are listed without detail.`
    : "");
  show($("task-unreadable"), unreadable > 0);

  const historySignature = JSON.stringify([task.id, task.history, task.flow, task.followup_origin]);
  if ($("task-runs").dataset.signature === historySignature) return;
  $("task-runs").dataset.signature = historySignature;
  renderTaskFlow(task.flow);
  renderTaskFollowup(task.followup_origin);

  const list = $("task-runs");
  clear(list);
  if (!history.length) {
    list.append(el("li", { text: "No run has started for this task yet." }));
  }
  for (const h of history) {
    const top = el("div", { class: "task-run-top" },
      el("span", { class: "task-run-n", text: `#${h.n}` }),
      h.status ? chip(h.badge || h.status, RUN_STATUS) : el("span", { class: "tag", text: "unreadable" }),
      el("a", { href: `#/queue/${encodeURIComponent(task.id)}/runs/${encodeURIComponent(h.id)}`, text: `Run ${h.short}`, title: h.id }),
      el("span", { class: "tag", "data-tone": "ink", text: h.kind }),
    );
    if (h.provisional) top.append(el("span", { class: "tag", "data-tone": "rust", text: "provisional" }));
    if (h.passes_of_run > 1) top.append(el("span", { class: "tag", "data-tone": "ink", text: `pass ${h.pass_n} of ${h.passes_of_run}` }));
    const li = el("li", {}, top, el("div", { class: "task-run-desc", text: h.description }));
    if (h.activity) li.append(el("p", { class: "run-activity-brief", text: h.activity }));
    if (h.outcome) li.append(el("div", { class: "task-run-out", text: h.outcome }));
    if (h.pr) li.append(el("a", { href: h.pr, target: "_blank", rel: "noopener noreferrer", text: "Pull request" }));
    list.append(li);
  }
}

function renderTaskCompletions(task) {
  let section = $("task-completions");
  if (!section) {
    section = el("section", { id: "task-completions", class: "task-completions", "aria-label": "Completion audit" });
    $("task-runs").before(section);
  }
  clear(section);
  show(section, Boolean(task));
  if (!task) return;
  section.append(el("h3", { class: "task-runs-h", text: "Completion audit" }));
  const events = Array.isArray(task.completion_history) ? task.completion_history : [];
  if (!events.length) {
    section.append(el("p", { class: "hint", text: "No recorded completion events. Older task records may have no audit history." }));
    return;
  }
  const list = el("ol", { class: "task-completion-events" });
  for (const event of events) {
    const actor = event.actor || {};
    const who = actor.kind === "chat" ? `chat ${actor.talk || "(unknown)"}` : actor.kind || "unknown";
    const reopening = event.action === "reopen";
    const item = el("li", {},
      el("p", { text: `${reopening ? "Reopened to Held" : "Completed"}${event.discard ? " (discard)" : ""} · ${who} · ${event.at || "time unknown"}` }),
      el("p", { text: `Prior task state: ${event.prior_status || "unknown"}. Reason: ${event.reason || "not recorded"}` }),
      el("p", { class: "task-completion-id", text: `Occurrence: ${event.occurrence || "unknown"}` }),
    );
    for (const [label, value] of [
      ["Prior hold reason", event.prior_hold_reason],
      ["Prior dependency reason", event.prior_block_reason],
      ["Prior error", event.prior_error],
    ]) {
      if (value) item.append(el("p", { text: `${label}: ${value}` }));
    }
    for (const error of event.unavailable_runs || []) {
      item.append(el("p", { class: "hint", text: `Retained outcome unavailable: ${error}` }));
    }
    const run = event.run;
    if (run) {
      item.append(el("p", { text: `Run ${run.id}: ${run.status || "unknown"} · PR: ${run.pr_state || "unknown"}${run.pr_head ? ` · head ${run.pr_head}` : ""}` }));
      if (Array.isArray(run.branches) && run.branches.length) item.append(el("p", { text: `Retained branches: ${run.branches.join(", ")}` }));
      if (run.pr_url) {
        const pr = el("p");
        linkify(pr, run.pr_url);
        item.append(pr);
      }
      if (run.error) item.append(el("p", { class: "hint", text: `Snapshot unavailable: ${run.error}` }));
    } else item.append(el("p", { class: "hint", text: "No run was recorded at this transition." }));
    list.append(item);
  }
  section.append(list);
}

/* The chart is drawn from `task.flow` as the server built it (nodes and edges
 * in order); nothing here infers why a run ended. Plain DOM, no SVG: a
 * vertical stack wraps at phone width and follows the theme's variables. */
/* The "Follow-up of" block. Every href except the pull request's was decided
 * by the API (`followup_origin`); the PR is a forge URL from a record, so it
 * goes through forgeUrl() and falls back to plain text. Cleared for any task
 * that is not a follow-up, so a previous task's block never lingers. */
function renderTaskFollowup(o) {
  const box = $("task-followup");
  clear(box);
  show($("task-followup-panel"), Boolean(o));
  if (!o) return;
  const row = (k, ...kids) => box.append(el("dt", { text: k }), el("dd", {}, ...kids));
  const link = (href, text, title) => (href ? el("a", { href, text, title }) : el("span", { text }));
  if (o.parent) {
    row("Parent task", link(o.parent.href, o.parent.title || o.parent.short, o.parent.id), chip(o.parent.status, TASK_STATUS));
  } else {
    row("Parent task", el("span", { text: "not in the queue any more" }));
  }
  row("Merged run", link(o.run.href, `Run ${o.run.short}`, o.run.id), o.run.status ? chip(o.run.status, RUN_STATUS) : el("span", { class: "tag", text: "unreadable" }));
  const prHref = forgeUrl(o.pr);
  row("Pull request", prHref ? el("a", { href: prHref, target: "_blank", rel: "noopener noreferrer", text: o.pr }) : el("span", { text: o.pr || "unknown" }));
  row("Findings", el("span", { text: (o.findings || []).join(", ") || "none recorded" }));
  row("Generation", el("span", { text: String(o.generation) }));
}

const FLOW_START = new Intl.DateTimeFormat(undefined, {
  year: "numeric", month: "short", day: "numeric",
  hour: "2-digit", minute: "2-digit", hourCycle: "h23",
  timeZoneName: "short",
});

function flowStartTime(node) {
  if (!node.time_expected) return null;
  const at = typeof node.started_at === "string" ? Date.parse(node.started_at) : NaN;
  if (!Number.isFinite(at)) {
    return el("span", { class: "flow-time", text: "Start time not recorded" });
  }
  return el("time", {
    class: "flow-time", datetime: node.started_at,
    text: `Started ${FLOW_START.format(at)}`,
  });
}

const FLOW_COST = { spent: "\u22121 attempt", refunded: "\u21ba refunded", unknown: "attempt unknown" };

function renderTaskFlow(flow) {
  const list = $("task-flow");
  clear(list);
  const nodes = flow && Array.isArray(flow.nodes) ? flow.nodes : [];
  setText($("task-flow-summary"), flow
    ? `${plural(flow.passes, "pass", "passes")} over ${plural(flow.runs, "run", "runs")} \u00b7 ${flow.attempts} of ${flow.max_attempts} attempts counted`
    : "");
  if (!flow) return;
  const edgeTo = new Map((flow.edges || []).map((e) => [e.to, e]));
  for (const n of nodes) {
    const e = edgeTo.get(n.key);
    if (e) {
      const cost = FLOW_COST[e.attempt];
      const li = el("li", { class: "flow-edge", "data-attempt": e.attempt, text: e.label });
      if (cost) li.append(el("span", { class: "flow-cost", text: cost }));
      list.append(li);
    }
    const top = el("div", { class: "flow-top" }, el("strong", { text: n.label }));
    if (n.status) top.append(chip(n.badge || n.status, n.status_of === "task" ? TASK_STATUS : RUN_STATUS));
    if (n.note) top.append(el("span", { class: "tag", "data-tone": n.note === "no verdict" ? "rust" : "ink", text: n.note }));
    if (n.run_kind && n.run_kind !== "unknown") top.append(el("span", { class: "tag", "data-tone": "ink", text: n.run_kind }));
    if (n.kind === "chat") top.append(el("span", { class: "tag", "data-tone": "ink", text: "chat" }));
    if (n.kind === "followup") top.append(el("span", { class: "tag", "data-tone": "ink", text: "follow-up" }));
    const attrs = { class: "flow-node", "data-kind": n.kind };
    if (n.kind === "run" && !n.decided && n.readable) attrs["data-undecided"] = "";
    if (!n.readable) attrs["data-unreadable"] = "";
    const box = el(n.href ? "a" : "div", n.href ? { ...attrs, href: n.href } : attrs, top);
    const time = flowStartTime(n);
    if (time) box.append(time);
    if (n.detail) box.append(el("div", { class: "flow-detail", text: n.detail }));
    list.append(el("li", {}, box));
  }
}

/* ---- run actions sheet -------------------------------------------------- */
function openRunActions() {
  const dialog = $("run-actions-sheet");
  if (!dialog.open) dialog.showModal();
}

function closeRunActions() {
  const dialog = $("run-actions-sheet");
  if (dialog.open) dialog.close();
}

/* ---- task actions sheet -------------------------------------------------
 * The task detail's counterpart of the run actions sheet: every operation the
 * Queue card offers, through the same renderers and handlers, with a host
 * that keeps its two-step state here and shows a refusal inside the sheet
 * (the banner from fail() would sit behind the open dialog). */
const taskSheet = { id: null, armed: {}, reason: "", completionReason: "", discard: false, repo: "", focus: false };

function taskSheetHost(id) {
  return {
    armed: (key) => taskSheet.id === id && Boolean(taskSheet.armed[key]),
    set: (key, on) => {
      if (taskSheet.id !== id) return;
      taskSheet.armed[key] = on;
      if (key === "hold" && !on) taskSheet.reason = "";
      if (key === "done" && !on) {
        taskSheet.completionReason = ""; taskSheet.discard = false;
        taskSheet.armed.doneDiscard = false;
        doneWarnings.delete(id);
      }
      taskSheet.focus = on;
      renderTaskActions(state.taskDetail.task);
    },
    focus: () => {
      const f = taskSheet.focus;
      taskSheet.focus = false;
      return f;
    },
    reason: () => taskSheet.reason,
    setReason: (v) => { taskSheet.reason = v; },
    completionReason: () => taskSheet.completionReason,
    setCompletionReason: (v) => { taskSheet.completionReason = v; },
    discard: () => taskSheet.discard,
    setDiscard: (v) => { taskSheet.discard = v; },
    refresh: (tid) => refreshTask(tid),
    error: (msg) => {
      if (taskSheet.id !== id) return;
      setText($("task-actions-error"), msg);
      show($("task-actions-error"), true);
    },
    deleted: async (tid) => {
      closeTaskActions();
      taskSheet.id = null;
      state.taskDetail = { id: null, task: null, error: null };
      if (location.hash !== "#/queue") location.hash = "#/queue";
      await loadQueue();
    },
  };
}

function renderTaskBlockers(task, box) {
  clear(box);
  const status = task && String(task.status_str || task.status || "");
  const visible = status === "blocked" || status === "held";
  show(box, visible);
  if (!visible) return;
  box.append(el("h2", { text: status === "blocked" ? "Resolve blockers" : "Held, not blocked" }));
  if (task.block_reason && status === "blocked") box.append(el("p", { text: `Dependency reason: ${task.block_reason}` }));
  if (status === "blocked") box.append(el("p", { text: "Hold overrides this dependency wait and clears its dependency references. A later Release can queue the task even if those dependencies are unfinished. Use the blocker controls below to resolve the actual dependencies." }));
  if (status === "held" || task.hold_reason || task.hold_source) {
    box.append(el("h3", { text: task.hold_source === "machine" ? "Machine hold recovery" : task.hold_source === "manual" ? "Manual hold recovery" : "Hold recovery" }));
  }
  if (task.hold_reason) box.append(el("p", { text: `Recorded hold reason: ${task.hold_reason}` }));
  else if (task.last_error) box.append(el("p", { text: `Last recorded failure: ${task.last_error}` }));
  if (task.recovery) box.append(el("p", { text: task.recovery }));
  const blockers = Array.isArray(task.blockers) ? task.blockers : [];
  if (status === "blocked" && !blockers.length) {
    box.append(el("p", { text: "Blocker details are unavailable. Refresh or inspect task triage; do not assume the dependencies are resolved." }));
  }
  const list = el("ul");
  for (const blocker of blockers) {
    const item = el("li", {},
      el("p", { text: `${blocker.kind}: ${blocker.id} (${blocker.state})` }),
      blocker.reason ? el("p", { text: blocker.reason }) : null,
      el("p", { text: blocker.resolves_itself ? "No operator action needed for this blocker." : "Inspect this blocker for resolution or recovery." }),
      el("p", { text: blocker.next }));
    const [route, id] = blocker.destination || [];
    if (["tasks", "chat", "questions"].includes(route) && id) {
      item.append(el("a", {
        class: "btn btn-quiet",
        href: `#/${route}/${encodeURIComponent(id)}`,
        text: route === "chat" ? "Open owning task chat" : route === "tasks" ? "Inspect dependency task" : "Inspect existing decision",
        onclick: closeTaskActions,
      }));
    }
    list.append(item);
  }
  if (blockers.length) box.append(list);
}

function renderTaskActions(task) {
  renderTaskBlockers(task, $("task-actions-blockers"));
  const boxes = ["immediate", "priority", "urgent", "edit", "hold", "done", "delete"].map((k) => $(`task-actions-${k}`));
  if (!task || task.id !== taskSheet.id) {
    taskSheet.id = task ? task.id : null;
    taskSheet.armed = {};
    taskSheet.reason = "";
    taskSheet.completionReason = "";
    taskSheet.discard = false;
    taskSheet.repo = "";
    taskSheet.focus = false;
    show($("task-actions-error"), false);
    setText($("task-actions-error"), "");
  }
  if (!task) {
    boxes.forEach(clear);
    boxes.forEach((box) => { delete box.dataset.signature; });
    closeTaskActions();
    return;
  }
  const [immediateBox, priorityBox, urgentBox, editBox, holdBox, doneBox, deleteBox] = boxes;
  const host = taskSheetHost(task.id);
  const status = String(task.status_str || task.status || "");
  const running = status === "running";
  const name = task.title || task.id;

  renderTaskImmediateBox(task, immediateBox, host, true);
  renderTaskUrgentBox(task, urgentBox, host);
  clear(priorityBox);
  const now = Number(task.priority) || 0;
  const lower = el("button", {
    class: "btn btn-quiet", type: "button", text: "Lower priority",
    disabled: running, onclick: () => changePriority(task.id, now - 1, host),
  });
  const raise = el("button", {
    class: "btn btn-quiet", type: "button", text: "Raise priority",
    disabled: running, onclick: () => changePriority(task.id, now + 1, host),
  });
  setAttr(lower, "aria-label", `Lower priority of ${name}`);
  setAttr(raise, "aria-label", `Raise priority of ${name}`);
  priorityBox.append(
    el("div", { class: "stakes-row" }, lower, raise),
    el("p", { class: "hint", text: running
      ? `Priority ${now}. A running task has left the pool the loop picks from, so its priority cannot change.`
      : `Priority ${now}.` }),
  );

  clear(editBox);
  if (status !== "done") {
    const editable = status === "queued" || status === "held";
    const edit = el("button", {
      class: "btn btn-quiet", type: "button", text: "Edit…", disabled: !editable,
      onclick: () => { closeTaskActions(); openTaskEdit(task); },
    });
    editBox.append(edit);
    if (!editable) editBox.append(el("p", { class: "hint", text: "Only a queued or held task's instruction can be edited." }));
  }

  if (["queued", "held", "failed", "parked"].includes(status)) {
    const repo = el("input", { type: "text", placeholder: "Repository path or owner/repo" });
    setAttr(repo, "aria-label", "New repository");
    repo.value = taskSheet.repo;
    repo.addEventListener("input", () => { taskSheet.repo = repo.value; });
    const reassign = el("button", { class: "btn btn-quiet", type: "button", text: "Reassign repository", onclick: async () => {
      if (!repo.value.trim()) return;
      reassign.disabled = true;
      try {
        const result = await postJson(API.reassign(task.id), { repo: repo.value.trim() });
        taskSheet.repo = "";
        closeTaskActions();
        await host.refresh(task.id);
        for (const note of result.reassignment_notes || []) {
          $("task-note").append(el("p", { text: note }));
          show($("task-note"), true);
          show($("task-why-panel"), true);
        }
      } catch (error) {
        host.error(error.message || String(error));
      } finally { reassign.disabled = false; }
    } });
    editBox.append(repo, reassign, el("p", { class: "hint", text: "Keeps task history and branches. Future work starts fresh in the new repository; held tasks remain held. Resolve retained PRs and active work first." }));
  }

  renderTaskHoldBox(host, task, holdBox);
  const doneSignature = `${task.id}:${status}:${host.armed("done")}:${host.armed("doneDiscard")}`;
  if (doneBox.dataset.signature !== doneSignature) {
    doneBox.dataset.signature = doneSignature;
    renderTaskDoneBox(host, task, doneBox);
  }
  renderTaskDeleteBox(host, task, deleteBox);
  if (running) {
    deleteBox.append(el("p", { class: "hint", text: "A running task cannot be held or deleted until its run ends." }));
  }
}

function openTaskActions() {
  const dialog = $("task-actions-sheet");
  if (!dialog.open) dialog.showModal();
}

function closeTaskActions() {
  const dialog = $("task-actions-sheet");
  if (dialog.open) dialog.close();
}

/* ---- task edit sheet ----------------------------------------------------
 * Full-text replacement, not append: the operator may want to rewrite the
 * task as much as add to it, so the field opens with the current instruction
 * already in it rather than blank - overwriting is how "add a clause" gets
 * typed, but starting from nothing is how the rest of it gets lost. */
let editingTaskId = null;
let taskEditBaseline = null;
let taskEditSaving = false;

function openTaskEdit(task) {
  if (taskEditSaving) return;
  editingTaskId = task.id;
  taskEditBaseline = {
    title: task.title || "", instruction: task.instruction || "",
    attemptLimit: String(task.attempt_limit ?? ""),
    implementers: String(task.solo ? 1 : task.overrides?.candidates || ""),
  };
  $("task-edit-implementers").value = taskEditBaseline.implementers;
  $("task-edit-attempt-limit").value = taskEditBaseline.attemptLimit;
  $("task-edit-attempts").textContent = `${Number(task.attempts) || 0} attempts counted. Leave the limit blank to inherit the daemon setting. Changing it does not reset attempts or release a held task.`;
  setAttr($("task-edit-history"), "href", `#/tasks/${encodeURIComponent(task.id)}`);
  $("task-edit-history").onclick = (event) => {
    if (taskEditSaving) event.preventDefault();
    else closeTaskEdit();
  };
  $("task-edit-title").value = task.title || "";
  $("task-edit-instruction").value = task.instruction || "";
  show($("task-edit-error"), false);
  setText($("task-edit-error"), "");
  const dialog = $("task-edit-sheet");
  if (!dialog.open) dialog.showModal();
  requestAnimationFrame(() => $("task-edit-title").focus({ preventScroll: true }));
}

function closeTaskEdit() {
  if (taskEditSaving) return;
  const dialog = $("task-edit-sheet");
  if (dialog.open) dialog.close();
  editingTaskId = null;
}

async function saveTaskEdit() {
  if (!editingTaskId || taskEditSaving) return;
  const id = editingTaskId;
  const title = $("task-edit-title").value.trim();
  const instruction = $("task-edit-instruction").value;
  const textChanged = title !== taskEditBaseline.title || instruction !== taskEditBaseline.instruction;
  if (textChanged && (!title || !instruction.trim())) {
    setText($("task-edit-error"), "Give both a title and an instruction.");
    show($("task-edit-error"), true);
    return;
  }
  const implementers = $("task-edit-implementers").value;
  const attemptLimit = $("task-edit-attempt-limit").value.trim();
  if (!$("task-edit-attempt-limit").validity.valid || (attemptLimit !== "" && (!Number.isSafeInteger(Number(attemptLimit)) || Number(attemptLimit) < 1))) {
    setText($("task-edit-error"), "Use a positive whole number for the attempt limit, or leave it blank.");
    show($("task-edit-error"), true);
    return;
  }
  const saved = [];
  const button = $("task-edit-save");
  const label = button.textContent;
  taskEditSaving = true;
  const fields = [$("task-edit-title"), $("task-edit-instruction"), $("task-edit-implementers"), $("task-edit-attempt-limit"), $("task-edit-close")];
  fields.forEach((field) => { field.disabled = true; });
  button.disabled = true;
  setText(button, "Saving…");
  try {
    if (textChanged) {
      await postJson(API.editTask(id), { title, instruction });
      taskEditBaseline.title = title;
      taskEditBaseline.instruction = instruction;
      saved.push("Title and instruction");
    }
    if (implementers !== taskEditBaseline.implementers) {
      await postJson(API.implementers(id), { implementers: Number(implementers) });
      taskEditBaseline.implementers = implementers;
      saved.push("Implementers");
    }
    if (attemptLimit !== taskEditBaseline.attemptLimit) {
      await postJson(API.attemptLimit(id), { attempt_limit: attemptLimit === "" ? null : Number(attemptLimit) });
      taskEditBaseline.attemptLimit = attemptLimit;
      saved.push("Attempt limit");
    }
    ok();
    announce(`Task ${shortId(id)} edited.`);
    taskEditSaving = false;
    closeTaskEdit();
    try { await refreshTask(id); } catch (error) { fail(`Saved task, but could not refresh: ${error.message}`); }
  } catch (error) {
    setText($("task-edit-error"), `${saved.length ? `${saved.join(" and ")} saved. Remaining changes were not saved. ` : "No changes saved by this attempt. "}${error.message}`);
    show($("task-edit-error"), true);
  } finally {
    taskEditSaving = false;
    fields.forEach((field) => { field.disabled = false; });
    button.disabled = false;
    setText(button, label);
  }
}

/* ---- theme ------------------------------------------------------------- */
const THEMES = ["auto", "light", "dark"];
const THEME_LABEL = {
  auto: "Colour theme: follow system",
  light: "Colour theme: light",
  dark: "Colour theme: dark",
};

function currentTheme() {
  const value = document.documentElement.dataset.theme;
  return THEMES.includes(value) ? value : "auto";
}

function applyTheme(theme) {
  if (theme === "auto") delete document.documentElement.dataset.theme;
  else document.documentElement.dataset.theme = theme;
  setAttr($("theme-toggle"), "aria-label", THEME_LABEL[theme]);
  setAttr($("theme-toggle"), "title", THEME_LABEL[theme]);
  try {
    if (theme === "auto") localStorage.removeItem("magi-theme");
    else localStorage.setItem("magi-theme", theme);
  } catch {
    /* localStorage is denied in private mode; the theme still applies now */
  }
}

/* The three ways an image reaches a composer: the file input's own `change`,
   a paste into the textarea, and a drop on either the composer or the
   transcript above it - "入力欄ないし会話パネル" is both, so both are drop
   targets. Takes `attach` as a parameter so a second composer could reuse
   this without this function needing to know which one it is wiring. */
function wireAttachments({ fileInput, say, turns, box, attach }) {
  const input = $(fileInput);
  input.addEventListener("change", () => {
    if (input.files && input.files.length) attach(input.files);
    input.value = "";   /* so picking the same file again still fires change */
  });

  $(box).addEventListener("paste", (event) => {
    const items = event.clipboardData && event.clipboardData.items;
    if (!items) return;
    const files = [...items]
      .filter((item) => item.kind === "file")
      .map((item) => item.getAsFile())
      .filter(Boolean);
    if (files.length === 0) return;
    /* Only when there is a picture to take: an ordinary text paste must not
       be swallowed just because this listener exists. */
    event.preventDefault();
    attach(files);
  });

  for (const id of [say, turns]) {
    const zone = $(id);
    zone.addEventListener("dragover", (event) => {
      if (!event.dataTransfer || ![...event.dataTransfer.types].includes("Files")) return;
      event.preventDefault();
      zone.classList.add("is-drop-target");
    });
    /* `relatedTarget` is what stops this from flickering as the pointer
       crosses a child element on the way out - a drag over `.turns` moves
       across many `<li>`s, each of which is its own dragleave otherwise. */
    zone.addEventListener("dragleave", (event) => {
      if (event.relatedTarget && zone.contains(event.relatedTarget)) return;
      zone.classList.remove("is-drop-target");
    });
    zone.addEventListener("drop", (event) => {
      zone.classList.remove("is-drop-target");
      if (!event.dataTransfer || event.dataTransfer.files.length === 0) return;
      event.preventDefault();
      attach(event.dataTransfer.files);
    });
  }
}

/* ---- boot -------------------------------------------------------------- */
/* A plain pageshow also retries, but only while a failure is recorded: an
   unconditional call would double the cold load's own fetch and, by advancing
   `gen`, make that first fetch's failure be ignored. */
function onPageShow(event) {
  if (event.persisted || unreachable.since !== null) resumeConnection();
}

function wire() {
  splitDivider.wireUp();
  wireDependencies();
  $("stats-unreadable-close").addEventListener("click", () => {
    if (state.stats) {
      saveUnreadableDismissed(state.stats.runs_unreadable);
      renderStats();
    }
  });
  $("run-actions-fab").addEventListener("click", openRunActions);
  $("task-actions-fab").addEventListener("click", openTaskActions);
  $("task-actions-close").addEventListener("click", closeTaskActions);
  $("task-actions-sheet").addEventListener("click", (event) => {
    if (event.target === event.currentTarget) closeTaskActions();
  });
  $("task-actions-sheet").addEventListener("close", () => {
    const fab = $("task-actions-fab");
    if (!fab.hidden) fab.focus({ preventScroll: true });
  });
  $("run-actions-close").addEventListener("click", closeRunActions);
  /* Clicking the backdrop hits the dialog element itself, since nothing else
     is there to catch it — a click on the sheet's own content lands on a
     descendant instead and never reaches this listener. */
  $("run-actions-sheet").addEventListener("click", (event) => {
    if (event.target === event.currentTarget) closeRunActions();
  });
  /* Fires for every close path — the close button, Escape (which the
     dialog's default "cancel" handling turns into a close), and the backdrop
     handler above — so the focus return only has to live in one place. */
  $("run-actions-sheet").addEventListener("close", () => {
    $("run-actions-fab").focus({ preventScroll: true });
  });

  document.addEventListener("click", (event) => {
    for (const menu of document.querySelectorAll(".task-action-menu[open]")) {
      if (!event.composedPath().includes(menu)) menu.open = false;
    }
  });
  $("task-edit-sheet").addEventListener("cancel", (event) => {
    if (taskEditSaving) event.preventDefault();
  });
  $("task-edit-close").addEventListener("click", closeTaskEdit);
  $("task-edit-save").addEventListener("click", saveTaskEdit);
  $("task-edit-sheet").addEventListener("click", (event) => {
    if (event.target === event.currentTarget) closeTaskEdit();
  });
  $("task-edit-sheet").addEventListener("close", () => {
    editingTaskId = null;
  });

  $("runs-filter-clear").addEventListener("click", clearRunsFilter);

  wireSearchBox("tasks", $("queue-search-input"), $("queue-search-clear"), setQueueSearch);
  $("queue-scope").addEventListener("change", (event) => selectQueueScope(event.target.value));
  $("queue-filter-clear").addEventListener("click", clearQueueFilters);
  wireSearchBox("runs", $("runs-search-input"), $("runs-search-clear"), setRunsSearch);
  wireSearchBox("chats", $("talks-search-input"), $("talks-search-clear"), setTalksSearch);

  $("theme-toggle").addEventListener("click", () => {
    const next = THEMES[(THEMES.indexOf(currentTheme()) + 1) % THEMES.length];
    applyTheme(next);
  });

  $("report-raw-toggle").addEventListener("click", () => {
    state.rawReport = !state.rawReport;
    if (state.rawReport) loadRawReport(state.detail.id);
    renderReportCards();
  });

  $("wrap-toggle").addEventListener("click", (event) => {
    state.wrap = !state.wrap;
    event.currentTarget.setAttribute("aria-pressed", String(state.wrap));
    $("run-report").dataset.wrap = state.wrap ? "1" : "0";
  });

  $("alert-retry").addEventListener("click", () => {
    ok();
    resetUnreachable();
    loadHealth({ applyRevisions: true, explicit: true });
    loadQuestions();
    if (state.route.name === "run" && state.detail.id) loadRun(state.detail.id);
    if (state.route.name === "talk" && state.talkDetail.id) loadTalk(state.talkDetail.id);
  });

  $("talk-start-go").addEventListener("click", startTalk);
  $("talks-unread-only").addEventListener("click", () => setTalksUnreadOnly(!state.talksUnreadOnly));
  $("talks-owner-only").addEventListener("click", () => setTalksOwnerOnly(!state.talksOwnerOnly));
  $("talks-unread-clear").addEventListener("click", () => {
    setTalksUnreadOnly(false);
    setTalksOwnerOnly(false);
    $("talks-unread-only").focus({ preventScroll: true });
  });
  $("talks-mark-all-read").addEventListener("click", markAllTalksRead);
  $("talk-say").addEventListener("submit", sendTalkTurn);
  $("talk-close-go").addEventListener("click", closeTalk);
  $("talk-stop").addEventListener("click", stopTalkTurn);
  $("f-talk-say").addEventListener("input", () => renderTalkClose());
  $("talk-agent").addEventListener("change", switchTalkAgent);
  $("talk-persona").addEventListener("change", switchTalkPersona);
  $("talk-implementers").addEventListener("change", switchTalkImplementers);
  $("talk-reopen-go").addEventListener("click", reopenTalk);
  wireRunPanels();
  wireRunTabs();
  $("runs-scope").addEventListener("change", (event) => {
    const [section, repo] = parseScopeValue(event.target.value);
    if (!section) clearRunsScope();
    else selectRunsFilter(section, repo, true);
  });
  $("talk-tasks-panel").addEventListener("toggle", () => {
    const panel = $("talk-tasks-panel");
    const talkId = panel.dataset.talkId;
    if (!talkId) return;
    const collapsed = loadCollapsed(TALK_TASKS_STORAGE_KEY);
    collapsed[talkId] = panel.open;
    saveCollapsed(TALK_TASKS_STORAGE_KEY, collapsed);
  });
  wireAttachments({
    fileInput: "talk-file-input", say: "talk-say", turns: "talk-turns", box: "f-talk-say",
    attach: attachTalkFiles,
  });
  /* Same accommodation `f-say` gets: Enter is a newline on a phone, Ctrl/Cmd
     with Enter sends. */
  $("f-talk-say").addEventListener("keydown", (event) => {
    if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
      event.preventDefault();
      $("talk-say").requestSubmit();
    }
  });

  $("panel-full-close").addEventListener("click", closePanel);
  /* Escape closes a dialog without a click, so the frame is dropped from the
     close event rather than from the button: a dismissed panel must not go
     on holding a live document. */
  $("panel-full").addEventListener("close", () => {
    clear($("panel-full-body"));
    clear($("panel-full-identity"));
  });

  $("attachment-view-close").addEventListener("click", closeAttachmentView);
  $("attachment-view").addEventListener("click", (event) => {
    if (event.target === event.currentTarget) closeAttachmentView();
  });
  $("attachment-view").addEventListener("close", () => {
    $("attachment-view-img").src = "";
  });

  window.addEventListener("hashchange", applyRoute);

  /* A phone spends most of its time with the screen off. Asking again on wake
     is what stops the operator reading a snapshot from an hour ago. */
  document.addEventListener("visibilitychange", () => {
    if (document.hidden) return;
    resumeConnection();
    /* The talk on screen may already hold turns that arrived - and were
       fetched - while this tab was hidden, in which case revisions have not
       moved since and the load above will not touch it. Re-render it
       directly so `renderTalk`'s now-unguarded markTalkRead sees it. */
    if (state.route.name === "talk" && state.talkDetail.id) renderTalk();
  });
  window.addEventListener("online", resumeConnection);
  window.addEventListener("pageshow", onPageShow);
}

/* ---- shared press feedback -------------------------------------------- */
let pressedControl = null;
let pressedAt = 0;
const PRESS_TARGET = 'button, a[href], summary, [role="button"], [role="link"], [role="tab"], [role="radio"], [role="checkbox"], [role="switch"], [role="menuitem"], [data-press]';

function wirePressFeedback() {
  const layer = $("press-feedback");
  const reduced = matchMedia("(prefers-reduced-motion: reduce)");
  let current = null;
  const clear = () => {
    if (!current) return;
    current.target.removeAttribute("data-pressed");
    current.glow?.remove();
    clearTimeout(current.timer);
    current = null;
  };
  document.addEventListener("pointerdown", (event) => {
    if (!event.isPrimary || event.button !== 0 || !(event.target instanceof Element)) return;
    clear();
    pressedControl = null;
    const target = event.target.closest(PRESS_TARGET);
    if (!target || target.matches(":disabled") || target.closest('[inert], [aria-disabled="true"]')) return;
    if (target.matches('.task-card') && !splitMedia?.matches) return;
    // Inputs and selectable content inside a clickable card keep their own interaction.
    const inner = event.target.closest('input, textarea, select, label, pre, [contenteditable], details');
    if (inner && inner !== target && target.contains(inner)) return;

    pressedControl = target;
    pressedAt = performance.now();
    let glow = null;
    // Read geometry before adding decorations. Multiline text, SVG and modal
    // top-layer content use colour feedback only; never paint above a dialog.
    if (!reduced.matches && target instanceof HTMLElement && target.getClientRects().length === 1 &&
        !target.closest('dialog[open]') && !document.querySelector('dialog[open]')) {
      const rect = target.getBoundingClientRect();
      const style = getComputedStyle(target);
      let left = Math.max(0, rect.left), top = Math.max(0, rect.top);
      let right = Math.min(innerWidth, rect.right), bottom = Math.min(innerHeight, rect.bottom);
      for (let parent = target.parentElement; parent; parent = parent.parentElement) {
        const css = getComputedStyle(parent);
        if (/(hidden|clip|auto|scroll)/.test(css.overflowX + css.overflowY)) {
          const box = parent.getBoundingClientRect();
          if (css.overflowX !== "visible") { left = Math.max(left, box.left); right = Math.min(right, box.right); }
          if (css.overflowY !== "visible") { top = Math.max(top, box.top); bottom = Math.min(bottom, box.bottom); }
        }
      }
      // Conservatively reject occlusion by sticky headers, floating controls,
      // or siblings. Rounded corners are sampled just inside the visible box.
      const pad = Math.min(12, (right - left) / 2, (bottom - top) / 2);
      const visible = right > left && bottom > top &&
        [[left + pad, top + pad], [right - pad, top + pad],
          [left + pad, bottom - pad], [right - pad, bottom - pad], [event.clientX, event.clientY]]
          .every(([x, y]) => target.contains(document.elementFromPoint(x, y)));
      if (visible) {
        glow = document.createElement("span");
        glow.className = "press-glow";
        const wave = document.createElement("span");
        const size = Math.min(240, Math.hypot(rect.width, rect.height) * 2);
        for (const [key, value] of Object.entries({
          left: `${rect.left}px`, top: `${rect.top}px`, width: `${rect.width}px`, height: `${rect.height}px`,
          'border-radius': style.borderRadius,
          'clip-path': `inset(${top - rect.top}px ${rect.right - right}px ${rect.bottom - bottom}px ${left - rect.left}px)`,
          '--press-x': `${event.clientX - rect.left}px`, '--press-y': `${event.clientY - rect.top}px`, '--press-size': `${size}px`,
        })) glow.style.setProperty(key, value);
        glow.append(wave);
      }
    }
    target.setAttribute("data-pressed", "");
    if (glow) layer.append(glow);
    current = { target, glow, pointerId: event.pointerId, timer: setTimeout(clear, 800) };
  }, { passive: true });
  document.addEventListener("pointerup", (event) => {
    if (!current || event.pointerId !== current.pointerId) return;
    current.target.removeAttribute("data-pressed");
    current.glow?.classList.add("is-released");
    clearTimeout(current.timer);
    if (!current.glow) { clear(); return; }
    current.glow.addEventListener("animationend", (event) => {
      if (event.target === current?.glow && event.animationName === "press-fade") clear();
    });
    current.timer = setTimeout(clear, 1200);
  }, { passive: true });
  for (const type of ["pointercancel", "scroll", "visibilitychange"]) {
    document.addEventListener(type, (event) => {
      if (event instanceof PointerEvent && current && event.pointerId !== current.pointerId) return;
      pressedControl = null;
      clear();
    }, { capture: true, passive: true });
  }
  window.addEventListener("blur", () => { pressedControl = null; clear(); });
  window.addEventListener("resize", clear, { passive: true });
  reduced.addEventListener("change", clear);
}

// Consume a recent press only for a mutation; GET polling never marks a control.
// Explicit pending scopes keep ownership of their existing accessibility state.
function pendingForRequest(init) {
  const target = pressedControl;
  if ((init?.method || "GET").toUpperCase() === "GET" || !target ||
      !target.isConnected || performance.now() - pressedAt > 600) return () => {};
  pressedControl = null;
  if (target.getAttribute("aria-busy") === "true") return () => {};
  const previous = target.getAttribute("aria-busy");
  target.setAttribute("aria-busy", "true");
  return () => {
    if (previous === null) target.removeAttribute("aria-busy");
    else target.setAttribute("aria-busy", previous);
  };
}

// Explicit operation scopes also cover keyboard activation and grouped controls.
async function withPending(buttons, action) {
  const previous = buttons.map(button => button.getAttribute("aria-busy"));
  buttons.forEach(button => button.setAttribute("aria-busy", "true"));
  try {
    return await action();
  } finally {
    buttons.forEach((button, index) => {
      if (previous[index] === null) button.removeAttribute("aria-busy");
      else button.setAttribute("aria-busy", previous[index]);
    });
  }
}

async function boot() {
  wirePressFeedback();
  applyTheme(currentTheme());
  wire();
  applyRoute();

  /* Health used to be awaited before the four view fetches even started,
     paying its round trip twice on every cold load - once for health, once
     for everything that does not actually need it. None of the four reads
     state.health at fetch time; the one place that does (runs_unreadable in
     renderRuns) already tolerates seeing it late, the same way needsOwnerCount
     falls back to health's own count until /api/questions has answered. So
     all five now share one round trip, and renderRuns runs once more after
     to pick up whichever of health/runs landed second. */
  subscribe();
  await Promise.allSettled([
    loadHealth(), loadRuns(), loadQueue(), loadQuestions(), loadTalks(), loadNotifications(),
  ]);
  if (state.health) {
    // The first stream event (or stream-down health poll) establishes list
    // revisions through successful reads, rather than an unrelated health read.
    state.rev.questions = state.health.questions_rev;
    state.rev.notifications = state.health.notifications_rev;
    state.rev.loop = state.health.loop_rev;
    if (state.health.loop) state.loop = state.health.loop;
  }
  renderRuns();

  setInterval(() => {
    if (document.hidden) return;
    loadHealth({ applyRevisions: !state.streamOpen });
    observeRunProgress();
  }, HEALTH_MS);
  setInterval(tickActive, 1000);
}

boot();
