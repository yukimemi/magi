//! Rendering checks for the web UI, in a real (headless) Chrome.
//!
//! The Rust-side tests of `web.rs` prove the API and the embedded assets are
//! served; none of them can see that a Queue row has lost its title or that two
//! labels sit on top of each other, because that only exists once CSS has laid
//! the page out. This test starts the real router against a seeded temp home,
//! opens the Queue, Runs and Chat pages at a desktop and a phone width, and
//! asserts *structural* invariants (a row has a visible title, nothing spills
//! out of its pane, the sticky header does not cover the heading, the console
//! stays clean) rather than pixels, so it does not need a golden image.
//!
//! No Chrome on the machine: the test says so and passes, unless `CI` is set,
//! where a missing browser is a failure (a check that silently stops running is
//! worse than one that fails). `MAGI_CHROME` names a binary explicitly.
//!
//! The server binds port 0. Never hard-code a port here.

#[path = "web_render/cdp.rs"]
mod cdp;
#[path = "web_render/dependencies.rs"]
mod dependencies;
#[path = "web_render/diag.rs"]
mod diag;
// Config-dependent scenes use `e2e!` to isolate their machine layer.
#[allow(unused_macros, unused_imports)]
mod common;

use std::collections::BTreeSet;
use std::net::Ipv4Addr;
use std::time::Duration;

use magi::queue::{Queue, Source, Task, TaskStatus};
use magi::run::{RunState, RunStatus};
use magi::talk::{self, Talks};
use serde_json::Value;

/// One page under test.
struct Case {
    name: &'static str,
    route: &'static str,
    /// The list pane whose width must hold.
    pane: &'static str,
    /// Every row of the list, whatever section it sits in.
    rows: &'static str,
    /// The page's `<h1>`.
    heading: &'static str,
    /// Selector for one seeded item, given its id; used to know the page has
    /// finished loading.
    link: fn(&str) -> String,
    /// How many of the seeded items (in seed order) the page shows without
    /// anything being expanded. Runs keeps finished ones in a collapsed
    /// section that renders no rows until opened.
    expect: usize,
}

const CASES: [Case; 3] = [
    Case {
        name: "queue",
        route: "#/queue",
        pane: "#view-queue",
        rows: "#queue-sections li.card:not(.skeleton)",
        heading: "queue-h",
        link: |id| format!("a[href=\"#/queue/{id}\"]"),
        expect: 5,
    },
    Case {
        name: "runs",
        route: "#/runs",
        pane: ".runs-main",
        rows: "#view-runs a.card.run-card",
        heading: "runs-h",
        link: |id| format!("a[href=\"#/runs/{id}\"]"),
        expect: 1,
    },
    Case {
        name: "chat",
        route: "#/chat",
        pane: "#view-talks",
        rows: "#talks-list a.card",
        heading: "talks-h",
        link: |id| format!("a[href=\"#/chat/{id}\"]"),
        expect: 3,
    },
];

/// `(width, height, mobile)`.
const VIEWPORTS: [(u32, u32, bool); 3] =
    [(1280, 900, false), (1950, 1000, false), (390, 844, true)];

/// Assertions that are known to fail today because another task is already
/// fixing the layout they describe. Matched as `(page, check)`; `*` is any
/// page. The test reports a hit instead of failing, and says so loudly when an
/// entry no longer fires so it gets removed.
///
/// Keep this to the specific assertion: no page-wide exclusion, no `#[ignore]`.
const KNOWN_FAILURES: &[(&str, &str, &str)] = &[];

/// The measurement, run inside the page. Returns `{ rows, failures: [[check,
/// detail]] }`. `ROWS`, `PANE` and `HEAD` are substituted as JSON strings.
const MEASURE: &str = r##"(() => {
  const ROWS = __ROWS__, PANE = __PANE__, HEAD = __HEAD__;
  const fails = [];
  const shown = (e) => {
    const r = e.getBoundingClientRect(), cs = getComputedStyle(e);
    return r.width > 0 && r.height > 0 && cs.display !== "none" && cs.visibility !== "hidden";
  };
  const hit = (a, b) =>
    a.left < b.right - 1 && b.left < a.right - 1 && a.top < b.bottom - 1 && b.top < a.bottom - 1;
  const pane = document.querySelector(PANE);
  if (!pane) fails.push(["pane-missing", PANE]);
  const pr = pane ? pane.getBoundingClientRect() : null;
  const pr0 = pr;
  if (pane && pane.scrollWidth > pane.clientWidth + 1)
    fails.push(["pane-overflow", `${[...pane.querySelectorAll("*")].filter((e) => e.getBoundingClientRect().right > pr0.right + 1).slice(0, 3).map((e) => e.tagName + "." + e.className + "#" + e.id).join(" | ")} ${PANE} scrollWidth ${pane.scrollWidth} > clientWidth ${pane.clientWidth}`]);
  let rows = 0;
  for (const row of document.querySelectorAll(ROWS)) {
    if (!shown(row)) continue; // a collapsed section's rows have no layout
    rows++;
    const rr = row.getBoundingClientRect();
    const link = row.querySelector("a[href]");
    const label = (row.getAttribute("href") || (link && link.getAttribute("href")) || "row").toString();
    if (pr && (rr.left < pr.left - 1 || rr.right > pr.right + 1))
      fails.push(["row-overflow", `${label}: ${rr.left}..${rr.right} outside ${pr.left}..${pr.right}`]);
    const title = row.querySelector(".card-title");
    if (!title || !shown(title) || !(title.innerText || "").trim()) {
      fails.push(["title-visible", `${label}: no visible title text`]);
      continue;
    }
    const tr = title.getBoundingClientRect();
    // Line 1 of a row is the title on the full row width, never a sliver.
    if (tr.width < rr.width * 0.5)
      fails.push(["title-narrow", `${label}: title ${Math.round(tr.width)}px of a ${Math.round(rr.width)}px row`]);
    for (const other of row.querySelectorAll(".card-top > *, .card-meta > *")) {
      if (other.contains(title) || title.contains(other) || !shown(other)) continue;
      if (hit(tr, other.getBoundingClientRect()))
        fails.push(["title-overlap", `${label}: title overlaps ${other.className || other.tagName}`]);
    }
  }
  window.scrollTo(0, 0);
  const h = document.getElementById(HEAD);
  if (!h || !shown(h)) fails.push(["heading-covered", `${HEAD} is not visible`]);
  else {
    const r = h.getBoundingClientRect();
    const top = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
    if (!top || !h.contains(top))
      fails.push(["heading-covered", `${HEAD} is covered by ${top ? (top.id || top.className || top.tagName) : "nothing"}`]);
  }
  return { rows, failures: fails };
})()"##;

/// Console errors, uncaught exceptions and browser-logged errors (CSP
/// violations arrive as `Log.entryAdded` with `source: security`).
fn console_problems(events: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    for e in events {
        let p = &e["params"];
        match e["method"].as_str().unwrap_or("") {
            "Runtime.exceptionThrown" => out.push(format!(
                "exception: {}",
                p["exceptionDetails"]["exception"]["description"]
                    .as_str()
                    .or(p["exceptionDetails"]["text"].as_str())
                    .unwrap_or("?")
            )),
            "Runtime.consoleAPICalled" if p["type"] == "error" => {
                out.push(format!("console.error: {}", p["args"]));
            }
            "Log.entryAdded" if p["entry"]["level"] == "error" => {
                let entry = &p["entry"];
                let text = entry["text"].as_str().unwrap_or("");
                let url = entry["url"].as_str().unwrap_or("");
                // The only tolerated noise: a browser asking for a favicon.
                if url.contains("favicon") || text.contains("favicon") {
                    continue;
                }
                out.push(format!(
                    "log[{}]: {text} {url}",
                    entry["source"].as_str().unwrap_or("?")
                ));
            }
            _ => {}
        }
    }
    out
}

fn known(page: &str, check: &str) -> Option<&'static str> {
    KNOWN_FAILURES
        .iter()
        .find(|(p, c, _)| (*p == page || *p == "*") && *c == check)
        .map(|(_, _, why)| *why)
}

/// Start the real router on an OS-chosen loopback port and return its URL.
async fn serve(
    home: &std::path::Path,
    queue: Queue,
    talks: Talks,
    runs_root: std::path::PathBuf,
    repo: &std::path::Path,
) -> String {
    serve_with_client_probe(home, queue, talks, runs_root, repo, ClientProbe::None).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DependencyRead {
    Pass,
    Wait,
    Fail,
}

type DependencyGate = tokio::sync::watch::Receiver<DependencyRead>;

enum ClientProbe {
    None,
    Queue,
    Settings,
    Questions,
    Connection,
    Run,
    Upgrade,
    TalkScroll,
    Goals,
    Dependencies { dependencies: DependencyGate },
}

// Expose the live module's functions without installing a second client that
// could render the same DOM from independent state.
async fn serve_with_client_probe(
    home: &std::path::Path,
    queue: Queue,
    talks: Talks,
    runs_root: std::path::PathBuf,
    repo: &std::path::Path,
    probe: ClientProbe,
) -> String {
    let worktrees = home.join("wt").join("magi");
    std::fs::create_dir_all(&worktrees).unwrap();
    let ui = magi::web::Ui::new(
        queue,
        magi::ask::Questions::at(home.join("questions")),
        talks,
        runs_root,
        home.to_path_buf(),
        repo.to_path_buf(),
    )
    .with_worktrees_root(worktrees);
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind loopback");
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let boot = !matches!(probe, ClientProbe::Connection | ClientProbe::Upgrade);
    let scroll_probe = matches!(probe, ClientProbe::TalkScroll);
    let exports = match probe {
        ClientProbe::None => None,
        ClientProbe::Queue => Some(
            "setChip, RUN_STATUS, TASK_STATUS, QUESTION_STATUS, TALK_STATUS, loadQueue, openTaskEdit, saveTaskEdit, closeTaskEdit",
        ),
        ClientProbe::Settings => Some("settingsState, renderSettings, loadSettings, saveSettings"),
        ClientProbe::Questions => Some(
            "state, storeReads, loadQuestionOrigins, shortId, renderQuestions, renderAsks, openPanel, closePanel, focusFirstAsk",
        ),
        ClientProbe::Run => Some(
            "state, loadRun, observeRunProgress, renderRunProgress, tickActive, applyRevisions_",
        ),
        ClientProbe::TalkScroll => Some("state, renderTalk, applyRoute, scheduleTalkPosition"),
        ClientProbe::Goals => Some("state, loadTalk, detailSections, renderTalk, renderTalkTasks"),
        ClientProbe::Dependencies { .. } => Some("loadDependencies, dependenciesState"),
        ClientProbe::Upgrade => {
            Some("state, upgrade, renderLoop, renderUpgradeError, loadHealth, ok")
        }
        ClientProbe::Connection => Some(
            "state, loadHealth, loadLoop, loadTalk, tickTalkWaits, loadStats, resumeConnection, onPageShow, unreachable, loadQueue, applyRevisions_, acceptTalkUpdate, renderTalkTasks, applyRoute, subscribe",
        ),
    };
    let instrumentation = if scroll_probe {
        r#"window.scrollCalls = [];
        const nativeScrollIntoView = Element.prototype.scrollIntoView;
        Element.prototype.scrollIntoView = function(options) {
          if (this.parentElement?.id === 'talk-turns')
            scrollCalls.push({ behavior: options.behavior, id: deck.state.talkDetail.id });
          return nativeScrollIntoView.call(this, options);
        };"#
    } else if matches!(probe, ClientProbe::Goals) {
        // These pages drive refreshes explicitly to isolate the effects of one
        // loadTalk from the independent revision stream. Keep the real stream
        // open so the client doesn't switch to revision polling.
        r#"if (new URLSearchParams(location.search).has('manual-goal-refresh')) {
          window.EventSource = class extends EventSource {
            addEventListener(type, ...args) {
              if (type !== 'change') super.addEventListener(type, ...args);
            }
          };
        }"#
    } else {
        ""
    };
    let router = ui.router().layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| async move {
            if let Some(exports) = exports.filter(|_| request.uri().path() == "/app.js") {
                use axum::response::IntoResponse;
                let source = include_str!("../assets/ui/app.js");
                let source = source
                    .trim_end()
                    .strip_suffix("boot();")
                    .expect("client boot entry");
                return (
                    [(axum::http::header::CONTENT_TYPE, "text/javascript")],
                    format!(
                        "{source}\nwindow.deck = {{ {exports} }};\n{instrumentation}\n\
                         window.queueReady = {};",
                        if boot { "boot()" } else { "Promise.resolve()" }
                    ),
                )
                    .into_response();
            }
            next.run(request).await
        },
    ));
    let router = if let ClientProbe::Dependencies { dependencies } = probe {
        router.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let gate =
                    (request.uri().path() == "/api/dependencies").then(|| dependencies.clone());
                async move {
                    if let Some(mut gate) = gate {
                        let _ = gate.wait_for(|mode| *mode != DependencyRead::Wait).await;
                        if *gate.borrow() == DependencyRead::Fail {
                            return axum::response::IntoResponse::into_response(
                                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            );
                        }
                    }
                    next.run(request).await
                }
            },
        ))
    } else {
        router
    };
    let requests = diag::Requests::register(&base);
    let router = router.layer(axum::middleware::from_fn(move |request, next| {
        requests.clone().record(request, next)
    }));
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    base
}

/// Seed the Queue: the first five tasks (in this order) are what the layout
/// test waits for; the rest cover the other sections and row shapes (blocked,
/// done, agent-filed from a chat, solo, attempts, no title).
fn seed_tasks(queue: &Queue, repo: &std::path::Path, run_id: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let long =
        "A task whose title is long enough to wrap onto several lines on a narrow phone screen";
    for (title, status) in [
        ("Running task", TaskStatus::Running),
        ("Queued task", TaskStatus::Queued),
        ("Held task", TaskStatus::Held),
        ("Failed task", TaskStatus::Failed),
        (long, TaskStatus::Queued),
        ("Blocked task", TaskStatus::Blocked),
        ("Done task", TaskStatus::Done),
        ("Solo task from a chat", TaskStatus::Queued),
        ("Task that was tried twice", TaskStatus::Running),
        ("", TaskStatus::Queued),
    ] {
        let source = if title.starts_with("Solo") {
            Source::Agent {
                run: "7dd7aaaa".to_owned(),
                node: magi::queue::CHAT_NODE.to_owned(),
            }
        } else {
            Source::Human
        };
        let mut t = Task::new(
            title.to_owned(),
            format!("Instruction for: {title}"),
            repo.to_path_buf(),
            source,
        );
        t.status = status;
        t.solo = title.starts_with("Solo");
        if title.contains("twice") {
            t.attempts = 2;
        }
        match status {
            // A run that exists, so the page does not chase a missing id.
            TaskStatus::Running => t.runs = vec![run_id.to_owned()],
            TaskStatus::Held => t.hold_reason = Some("held by hand".to_owned()),
            TaskStatus::Failed => t.last_error = Some("the gate failed".to_owned()),
            _ => {}
        }
        queue.put(&mut t).expect("seed task");
        ids.push(t.id.clone());
    }
    ids
}

#[tokio::test]
async fn pages_render_with_visible_titles_and_no_console_errors() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI is set but no Chrome/Chromium was found (set MAGI_CHROME)"
        );
        eprintln!("SKIP web_render: no Chrome/Chromium found (set MAGI_CHROME to run it)");
        return;
    };

    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");

    // --- seed ------------------------------------------------------------
    let queue = Queue::at(home.join("queue"));
    let talks = Talks::at(home.join("talks"));
    let runs_root = home.join("runs");

    let mut run_ids = Vec::new();
    for (id, status, text) in [
        (
            "20260901-000001-aa01",
            RunStatus::Reviewing,
            "Add a retry budget to the fetch loop",
        ),
        (
            "20260901-000002-aa02",
            RunStatus::Blocked,
            "Rework the settings screen so that every field carries a long and \
             rather descriptive instruction title that has to wrap on a phone",
        ),
    ] {
        let mut run = RunState::new(
            fx.repo.clone(),
            "main".to_owned(),
            "0000000".to_owned(),
            text.to_owned(),
            fx.config.clone(),
        );
        run.id = id.to_owned();
        run.status = status;
        run.save_under(&home).expect("seed run");
        run_ids.push(id.to_owned());
    }

    let task_ids = seed_tasks(&queue, &fx.repo, &run_ids[0]);

    let agent = fx.config.agents[0].id.clone();
    let mut talk_ids = Vec::new();
    for text in [
        "How does the queue pick the next task?",
        "A much longer opening question that keeps going so the conversation \
         title has to be clipped or wrapped rather than pushing the row wide",
        "Short one",
    ] {
        let mut t =
            talk::begin(&talks, &fx.config, fx.repo.clone(), Some(&agent)).expect("seed talk");
        talk::record(&mut t, &talks, text, Vec::new()).expect("seed turn");
        talk_ids.push(t.id.clone());
    }
    // A live decision, a manual stop, and an idle chat are different cases.
    let mut owed = Task::new(
        "Pick a storage engine".into(),
        "decide".into(),
        fx.repo.clone(),
        Source::Human,
    );
    owed.chat = Some(talk_ids[1].clone());
    queue.put(&mut owed).expect("seed owed task");
    magi::task_inquiry::Outbox::at(&home)
        .file(&owed, None, "test".into(), "Pick a database", "details")
        .expect("seed decision");
    let mut held = Task::new(
        "Review keyboard shortcuts".into(),
        "review".into(),
        fx.repo.clone(),
        Source::Human,
    );
    held.chat = Some(talk_ids[2].clone());
    held.hold_manual(Some("stopped by the owner".into()));
    queue.put(&mut held).expect("seed manual hold");

    // --- serve on an OS-chosen port ---------------------------------------
    let base = serve(&home, queue, talks, runs_root, &fx.repo).await;

    // --- drive ------------------------------------------------------------
    let mut browser = cdp::Browser::launch(&chrome)
        .await
        .unwrap_or_else(|e| panic!("could not start Chrome at {}: {e}", chrome.display()));

    let mut failures: Vec<String> = Vec::new();
    let mut hits: BTreeSet<(String, String)> = BTreeSet::new();

    for case in &CASES {
        let ids = match case.name {
            "queue" => &task_ids,
            "runs" => &run_ids,
            _ => &talk_ids,
        };
        for &(w, h, mobile) in &VIEWPORTS {
            let tag = format!("{} @{w}px", case.name);
            let url = format!("{base}{}", case.route);
            let page = browser
                .open_page(&url, w, h, mobile)
                .await
                .unwrap_or_else(|e| panic!("{tag}: open: {e}"));

            // Ready once every seeded item has its row in the DOM.
            let all = ids
                .iter()
                .take(case.expect)
                .map(|id| format!("!!document.querySelector('{}')", (case.link)(id)))
                .collect::<Vec<_>>()
                .join(" && ");
            if let Err(e) = browser.wait_for(&page, &all, Duration::from_secs(30)).await {
                // What the page showed instead is the first thing a failure needs.
                let seen = browser
                    .eval(
                        &page,
                        "document.querySelector('main').innerText.slice(0, 600)",
                    )
                    .await
                    .unwrap_or_default();
                let console = console_problems(&browser.take_events(&page.session));
                panic!("{tag}: {e}\npage text: {seen}\nconsole: {console:?}");
            }
            // Fonts, then two frames, so layout has settled before measuring.
            browser
                .eval(
                    &page,
                    "document.fonts.ready.then(() => new Promise(r => \
                     requestAnimationFrame(() => requestAnimationFrame(() => r(true)))))",
                )
                .await
                .unwrap_or_else(|e| panic!("{tag}: settle: {e}"));
            // Sections such as Held default to collapsed on a fresh profile and
            // a collapsed row has no layout; open them so every seeded row is
            // measured, not just the ones that happen to be expanded.
            browser
                .eval(
                    &page,
                    "document.querySelectorAll('details.list-section').forEach((d) => { d.open = true; })",
                )
                .await
                .unwrap_or_else(|e| panic!("{tag}: expand: {e}"));
            browser.settle(Duration::from_millis(300)).await.unwrap();

            let script = MEASURE
                .replace("__ROWS__", &Value::from(case.rows).to_string())
                .replace("__PANE__", &Value::from(case.pane).to_string())
                .replace("__HEAD__", &Value::from(case.heading).to_string());
            let out = browser
                .eval(&page, &script)
                .await
                .unwrap_or_else(|e| panic!("{tag}: measure: {e}"));

            if case.name == "chat" {
                let states = browser
                    .eval(
                        &page,
                        "JSON.stringify([...document.querySelectorAll('#talks-list li')].map(li => ({ \
                           id: li.querySelector('a.card').dataset.talkId, \
                           label: li.querySelector('.talk-state-label').textContent, \
                           reason: li.querySelector('.talk-state-reason').innerText, \
                           visible: li.querySelector('.talk-state').getClientRects().length > 0, \
                           width: li.querySelector('.talk-state').getBoundingClientRect().right \
                             <= document.documentElement.clientWidth })))",
                    )
                    .await
                    .unwrap_or_else(|e| panic!("{tag}: states: {e}"));
                let states: Vec<Value> =
                    serde_json::from_str(states.as_str().unwrap_or("[]")).unwrap_or_default();
                for st in &states {
                    let id = st["id"].as_str().unwrap_or("");
                    let label = st["label"].as_str().unwrap_or("");
                    let want = if id == talk_ids[1] {
                        "Decision needed"
                    } else if id == talk_ids[2] {
                        assert_eq!(st["reason"], "stopped by the owner", "{tag}");
                        "On hold"
                    } else {
                        "Idle"
                    };
                    if !label.starts_with(want) {
                        failures.push(format!("{tag}: {id} status {label:?}, expected {want}"));
                    }
                    if st["visible"] != true || st["width"] != true {
                        failures.push(format!("{tag}: {id} status badge hidden or clipped"));
                    }
                }
                if states.len() < talk_ids.len() {
                    failures.push(format!("{tag}: only {} status badges", states.len()));
                }
                browser
                    .eval(&page, "document.getElementById('talks-owner-only').click()")
                    .await
                    .expect("filter decisions and holds");
                browser
                    .wait_for(
                        &page,
                        &format!(
                            "document.querySelectorAll('#talks-list li').length === 2 && \
                             !!document.querySelector('[data-talk-id=\"{}\"]') && \
                             !!document.querySelector('[data-talk-id=\"{}\"]')",
                            talk_ids[1], talk_ids[2]
                        ),
                        Duration::from_secs(10),
                    )
                    .await
                    .expect("decision and hold stay visible; idle is filtered out");
                browser
                    .eval(
                        &page,
                        &format!(
                            "document.querySelector('[data-talk-id=\"{}\"]').click()",
                            talk_ids[2]
                        ),
                    )
                    .await
                    .expect("open held conversation");
                browser
                    .wait_for(
                        &page,
                        "!document.getElementById('talk-task-progress-open').hidden",
                        Duration::from_secs(10),
                    )
                    .await
                    .expect("linked tasks loaded");
                browser
                    .eval(
                        &page,
                        "document.getElementById('talk-task-progress-open').click()",
                    )
                    .await
                    .expect("expand linked tasks");
                browser
                    .wait_for(
                        &page,
                        "document.querySelector('#talk-tasks .talk-state-reason')?.innerText \
                         === 'Hold reason: stopped by the owner' && \
                         document.querySelector('#talk-tasks .talk-state-reason').getClientRects().length > 0",
                        Duration::from_secs(10),
                    )
                    .await
                    .expect("hold reason visible in conversation");
            }

            let rows = out["rows"].as_u64().unwrap_or(0);
            if (rows as usize) < case.expect {
                failures.push(format!(
                    "{tag}: {rows} visible row(s) rendered, expected {}",
                    case.expect
                ));
            }
            for f in out["failures"].as_array().into_iter().flatten() {
                let check = f[0].as_str().unwrap_or("?");
                let detail = f[1].as_str().unwrap_or("");
                match known(case.name, check) {
                    Some(why) => {
                        eprintln!("KNOWN FAILURE [{tag}] {check} ({why}): {detail}");
                        hits.insert((case.name.to_owned(), check.to_owned()));
                    }
                    None => failures.push(format!("{tag}: {check}: {detail}")),
                }
            }
            browser.settle(Duration::from_millis(200)).await.unwrap();
            for p in console_problems(&browser.take_events(&page.session)) {
                failures.push(format!("{tag}: {p}"));
            }
            browser.close_page(&page).await;
        }
    }

    for (p, c, why) in KNOWN_FAILURES {
        if !hits.contains(&((*p).to_owned(), (*c).to_owned())) {
            eprintln!(
                "NOTE: known failure ({p}, {c}) [{why}] did not fire; \
                 remove it from KNOWN_FAILURES in tests/web_render.rs"
            );
        }
    }

    assert!(
        failures.is_empty(),
        "web UI rendering regressions:\n  {}",
        failures.join("\n  ")
    );
}

#[tokio::test]
async fn backlog_admission_badges_fit_short_and_wrapped_messages() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "CI requires Chrome");
        eprintln!("SKIP web_render: no Chrome/Chromium found");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let holder = "another run executing verification with the shared build cache lease";
    let mut workers = Vec::new();
    let mut cases = Vec::new();
    for waiting in [false, true] {
        let mut run = RunState::new(
            fx.repo.clone(),
            "main".into(),
            "0000000".into(),
            "Verify changes".into(),
            fx.config.clone(),
        );
        run.status = RunStatus::Reviewing;
        if waiting {
            run.resource_wait = Some(magi::run::ResourceWait {
                node: "e2e".into(),
                kind: "shared build cache".into(),
                holder: holder.into(),
                since: jiff::Timestamp::now(),
                limit_secs: 600,
            });
        }
        run.save_under(&home).unwrap();
        let mut task = Task::new(
            if waiting {
                "Waiting task"
            } else {
                "Running task"
            }
            .into(),
            "Verify changes".into(),
            fx.repo.clone(),
            Source::Human,
        );
        task.urgent = waiting;
        task.start(run.id);
        queue.put(&mut task).unwrap();
        workers.push(magi::daemon::live_task_fixture(&home, &task.id).unwrap());
        let mut label = "Running (standalone, ordinary lane)".to_owned();
        if waiting {
            label.push_str(&format!(" — waiting for shared build cache ({holder})"));
        }
        cases.push((task.id, label, waiting));
    }

    let base = serve(
        &home,
        queue,
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    for (w, h, mobile) in [(390, 844, true), (1280, 900, false)] {
        let page = browser
            .open_page(&format!("{base}#/queue"), w, h, mobile)
            .await
            .unwrap();
        for (id, label, wrapped) in &cases {
            let selector =
                format!("#queue-sections li[data-task-id='{id}'] .task-admission-status");
            let selector = serde_json::to_string(&selector).unwrap();
            browser
                .wait_for(
                    &page,
                    &format!(
                        "document.querySelector({selector})?.getBoundingClientRect().height > 0"
                    ),
                    Duration::from_secs(30),
                )
                .await
                .unwrap();
            let measurement = browser
                .eval(
                    &page,
                    &format!(
                        r#"document.fonts.ready.then(() => {{
                          const badge = document.querySelector({selector});
                          const card = badge.closest('.task-card');
                          const pane = badge.closest('#view-queue');
                          const bounds = badge.getBoundingClientRect();
                          const range = document.createRange();
                          range.selectNodeContents(badge);
                          const lines = [...range.getClientRects()];
                          const style = getComputedStyle(badge);
                          const colors = s => [s.backgroundColor, s.color,
                            s.borderTopColor, s.borderRightColor, s.borderBottomColor, s.borderLeftColor];
                          const probe = document.createElement('span');
                          probe.style.cssText = 'position:fixed;visibility:hidden';
                          card.appendChild(probe);
                          const expectedColors = (bg, ink, border) => {{
                            probe.style.backgroundColor = `var(${{bg}})`;
                            probe.style.color = `var(${{ink}})`;
                            probe.style.borderColor = `var(${{border}})`;
                            return colors(getComputedStyle(probe));
                          }};
                          const blue = expectedColors('--tint-blue', '--on-blue', '--on-blue');
                          const rust = expectedColors('--on-rust', '--tint-rust', '--on-rust');
                          probe.remove();
                          const urgent = card.querySelector('.tag-urgent');
                          const cardBounds = card.getBoundingClientRect();
                          const radii = s => [s.borderTopLeftRadius, s.borderTopRightRadius,
                            s.borderBottomRightRadius, s.borderBottomLeftRadius];
                          const radius = radii(style);
                          const root = document.documentElement;
                          const token = parseFloat(style.getPropertyValue('--radius-sm'));
                          const oldStyle = root.getAttribute('style');
                          const override = token === 5 ? '6px' : '5px';
                          root.style.setProperty('--radius-sm', override);
                          const follows = radii(style).every(r => r === override);
                          const urgentUnchanged = urgent !== null &&
                            urgent.getBoundingClientRect().height > 0 &&
                            JSON.stringify(colors(getComputedStyle(urgent))) === JSON.stringify(rust) &&
                            radii(getComputedStyle(urgent)).every(r => r === '2px');
                          if (oldStyle === null) root.removeAttribute('style');
                          else root.setAttribute('style', oldStyle);
                          return {{
                            text: badge.innerText,
                            state: badge.dataset.state,
                            radiusMatches: radius.every(r => parseFloat(r) === token),
                            follows,
                            blueColors: JSON.stringify(colors(style)) === JSON.stringify(blue),
                            urgentUnchanged,
                            lines: lines.length,
                            contained: lines.every(r => r.left >= bounds.left - 1 &&
                              r.right <= bounds.right + 1 && r.top >= bounds.top - 1 &&
                              r.bottom <= bounds.bottom + 1),
                            insideCard: bounds.left >= cardBounds.left - 1 &&
                              bounds.right <= cardBounds.right + 1 && bounds.top >= cardBounds.top - 1 &&
                              bounds.bottom <= cardBounds.bottom + 1,
                            overflow: [badge, card, pane, document.documentElement].some(
                              e => e.scrollWidth > e.clientWidth + 1) ||
                              badge.scrollHeight > badge.clientHeight + 1
                          }};
                        }})"#
                    ),
                )
                .await
                .unwrap();
            eprintln!("{w}px: {measurement}");
            assert_eq!(measurement["text"], label.as_str());
            assert_eq!(measurement["state"], "running");
            let lines = measurement["lines"].as_u64().unwrap();
            if *wrapped {
                assert!(lines > 1);
                assert_eq!(measurement["urgentUnchanged"], true);
            } else {
                assert_eq!(lines, 1);
            }
            assert_eq!(measurement["contained"], true);
            assert_eq!(measurement["overflow"], false);
            assert_eq!(measurement["insideCard"], true);
            assert_eq!(measurement["radiusMatches"], true);
            assert_eq!(measurement["follows"], true);
            assert_eq!(measurement["blueColors"], true);
        }
        assert!(console_problems(&browser.take_events(&page.session)).is_empty());
        browser.close_page(&page).await;
    }
}

/// The Runs search over a history longer than the loaded window: a match that
/// only the server saw is listed as an extra row and must not be counted as
/// hidden, and a run whose text is markup must be shown as text, not parsed.
#[tokio::test]
async fn runs_search_counts_extra_rows_as_shown_and_never_parses_hit_text() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI is set but no Chrome/Chromium was found (set MAGI_CHROME)"
        );
        eprintln!("SKIP web_render: no Chrome/Chromium found (set MAGI_CHROME to run it)");
        return;
    };

    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let talks = Talks::at(home.join("talks"));

    // The page loads the newest RUN_LIMIT (50) runs; the oldest of 51 is
    // outside that window, and so is only reachable through the search.
    const WINDOW: usize = 50;
    let markup = "<img src=x id=pwn>";
    for n in 1..=WINDOW + 1 {
        let text = match n {
            1 => format!("zebrafruit outside the window {markup}"),
            n if n == WINDOW + 1 => "zebrafruit inside the window".to_owned(),
            n => format!("ordinary run {n}"),
        };
        let mut run = RunState::new(
            fx.repo.clone(),
            "main".to_owned(),
            "0000000".to_owned(),
            text,
            fx.config.clone(),
        );
        run.id = format!("20260901-{n:06}-bb{n:02}");
        run.status = RunStatus::Reviewing;
        run.save_under(&home).expect("seed run");
    }

    let base = serve(&home, queue, talks, home.join("runs"), &fx.repo).await;
    let mut browser = cdp::Browser::launch(&chrome)
        .await
        .unwrap_or_else(|e| panic!("could not start Chrome at {}: {e}", chrome.display()));
    let page = browser
        .open_page(&format!("{base}#/runs"), 1280, 900, false)
        .await
        .expect("open");
    let w = Duration::from_secs(30);
    browser
        // The input is in the static HTML, so it exists before the module
        // script has wired its listener; `#runs-search` is un-hidden only by
        // `renderRuns`, which runs after `wire()`.
        .wait_for(
            &page,
            "(() => { const b = document.getElementById('runs-search'); \
             return !!b && !b.hidden; })()",
            w,
        )
        .await
        .expect("search box");
    browser
        .eval(
            &page,
            "(() => { const i = document.getElementById('runs-search-input'); \
             i.value = 'zebrafruit'; i.dispatchEvent(new Event('input', { bubbles: true })); \
             return true; })()",
        )
        .await
        .expect("type");
    browser
        .wait_for(
            &page,
            "(document.getElementById('runs-search-status').textContent || '').includes('match')",
            w,
        )
        .await
        .expect("search answered");

    let out = browser
        .eval(
            &page,
            "({ status: document.getElementById('runs-search-status').textContent, \
               extra: document.querySelectorAll('#runs-search-extra li').length, \
               pwn: document.querySelectorAll('#pwn').length, \
               snippet: [...document.querySelectorAll('.card-snippet')].map((e) => e.textContent).join('\\n') })",
        )
        .await
        .expect("read");
    let status = out["status"].as_str().unwrap_or_default();
    assert!(status.starts_with("2 runs match"), "status: {status}");
    assert!(
        !status.contains("hidden"),
        "extra rows counted as hidden: {status}"
    );
    assert_eq!(
        out["extra"], 1,
        "the out-of-window hit is one extra row: {out}"
    );
    assert_eq!(out["pwn"], 0, "hit text was parsed as markup: {out}");
    assert!(
        out["snippet"].as_str().unwrap_or_default().contains(markup),
        "snippet should show the markup literally: {out}"
    );
    browser.close_page(&page).await;
}

/// A follow-up task shows where it came from: the flow chart opens with a link
/// to the parent task with a visible label, the detail page has a "Follow-up
/// of" block, and the Queue card carries a chip. Both widths.
#[tokio::test]
async fn followup_task_links_back_to_its_parent() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI is set but no Chrome/Chromium was found (set MAGI_CHROME)"
        );
        eprintln!("SKIP web_render: no Chrome/Chromium found (set MAGI_CHROME to run it)");
        return;
    };

    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let talks = Talks::at(home.join("talks"));

    let mut parent = Task::new(
        "Parent task that was merged".to_owned(),
        "Do the parent thing".to_owned(),
        fx.repo.clone(),
        Source::Human,
    );
    parent.status = TaskStatus::Done;
    queue.put(&mut parent).expect("seed parent");
    let mut child = Task::new(
        "Follow-up of the parent".to_owned(),
        "Fix what was left open".to_owned(),
        fx.repo.clone(),
        Source::Agent {
            run: "20260901-000001-aa01".to_owned(),
            node: "followup".to_owned(),
        },
    );
    child.followup = Some(magi::queue::FollowUp {
        run: "20260901-000001-aa01".to_owned(),
        origin_task: Some(parent.id.clone()),
        pr: "https://github.com/example/repo/pull/7".to_owned(),
        findings: vec!["R3-1-1".to_owned(), "R3-1-2".to_owned()],
        generation: 1,
    });
    child.start("missing-flow-run".to_owned());
    queue.put(&mut child).expect("seed child");

    let base = serve(&home, queue, talks, home.join("runs"), &fx.repo).await;
    let mut browser = cdp::Browser::launch(&chrome)
        .await
        .unwrap_or_else(|e| panic!("could not start Chrome at {}: {e}", chrome.display()));
    for &(w, h, mobile) in &VIEWPORTS {
        let page = browser
            .open_page(&format!("{base}#/tasks/{}", child.id), w, h, mobile)
            .await
            .expect("open");
        browser
            .wait_for(
                &page,
                "!!document.querySelector('#task-flow .flow-node')",
                Duration::from_secs(30),
            )
            .await
            .unwrap_or_else(|e| panic!("@{w}px: {e}"));
        let out = browser
            .eval(
                &page,
                "(() => { const n = document.querySelector('#task-flow .flow-node'); \
                   const s = n.querySelector('strong'); const r = s.getBoundingClientRect(); \
                   const b = document.getElementById('task-followup'); \
                   return { tag: n.tagName, href: n.getAttribute('href'), kind: n.dataset.kind, \
                     label: s.textContent, visible: r.width > 0 && r.height > 0, \
                     panelHidden: document.getElementById('task-followup-panel').hidden, \
                     block: b.textContent, \
                     flowTimes: [...document.querySelectorAll('#task-flow .flow-time')].map(t => ({ \
                       tag: t.tagName, text: t.textContent, datetime: t.getAttribute('datetime'), \
                       fits: t.getBoundingClientRect().right <= innerWidth })), \
                     runHref: document.querySelector('#task-flow [data-kind=run]').getAttribute('href'), \
                     contextTime: !!n.querySelector('.flow-time'), \
                     spill: document.documentElement.scrollWidth > document.documentElement.clientWidth }; })()",
            )
            .await
            .expect("read");
        let tag = format!("@{w}px: {out}");
        assert_eq!(out["tag"], "A", "{tag}");
        assert_eq!(out["kind"], "followup", "{tag}");
        assert_eq!(
            out["href"].as_str(),
            Some(format!("#/tasks/{}", parent.id).as_str()),
            "{tag}"
        );
        assert!(
            out["label"]
                .as_str()
                .is_some_and(|l| l.starts_with("Follow-up of ") && l.len() > 13),
            "{tag}"
        );
        assert_eq!(out["visible"], true, "{tag}");
        assert_eq!(out["panelHidden"], false, "{tag}");
        let block = out["block"].as_str().unwrap_or_default();
        assert!(
            block.contains("R3-1-1, R3-1-2") && block.contains("pull/7"),
            "{tag}"
        );
        assert_eq!(out["contextTime"], false, "{tag}");
        assert_eq!(out["runHref"], "#/runs/missing-flow-run", "{tag}");
        let times = out["flowTimes"].as_array().expect("flow timestamps");
        assert_eq!(times.len(), 3, "{tag}");
        assert_eq!(times[0]["tag"], "TIME", "{tag}");
        assert_eq!(times[0]["datetime"], child.created_at.to_string(), "{tag}");
        assert!(
            times[0]["text"].as_str().unwrap().starts_with("Started "),
            "{tag}"
        );
        for time in &times[1..] {
            assert_eq!(time["text"], "Start time not recorded", "{tag}");
            assert!(time["datetime"].is_null(), "{tag}");
        }
        assert!(times.iter().all(|t| t["fits"] == true), "{tag}");
        assert_eq!(out["spill"], false, "{tag}");
        browser.close_page(&page).await;

        let page = browser
            .open_page(&format!("{base}#/queue"), w, h, mobile)
            .await
            .expect("open queue");
        browser
            .wait_for(
                &page,
                "[...document.querySelectorAll('.task-card .tag')].some((e) => e.textContent === 'follow-up' && e.getClientRects().length > 0)",
                Duration::from_secs(30),
            )
            .await
            .unwrap_or_else(|e| panic!("queue @{w}px: {e}"));
        browser.close_page(&page).await;
    }
}

common::e2e! {
async fn queued_task_companion_chat_links_are_visible_and_navigable() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP companion chat links: no Chrome");
        return;
    };
    let fx = common::queue_chat_fixture(common::home_lock().await);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let task = common::file_queue_chat_cli(&fx);
    let chat = task.chat.as_deref().expect("queue-time chat");
    let mut pending = Task::new("Pending chat".into(), "Wait for chat".into(), fx.repo.clone(), Source::Human);
    pending.chat_reservation = magi::queue::ChatReservation::Pending;
    queue.put(&mut pending).unwrap();
    let base = serve(&home, queue, Talks::at(home.join("talks")), home.join("runs"), &fx.repo).await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    for &(w, h, mobile) in &VIEWPORTS {
        let page = browser.open_page(&format!("{base}#/chat"), w, h, mobile).await.expect("chat list");
        browser.wait_for(&page, &format!("document.querySelector('[data-talk-id=\"{chat}\"] .card-title')?.textContent === 'Create the queue chat example'"), Duration::from_secs(30)).await.expect("automatic chat title");
        let row = browser.eval(&page, &format!(r#"(() => {{
            const card = document.querySelector('[data-talk-id="{chat}"]');
            const label = card.querySelector('.talk-purpose');
            const link = card.parentElement.querySelector('.talk-purpose-link');
            return {{label: label.title, text: label.textContent, href: link.getAttribute('href'),
                visible: label.getClientRects().length > 0 && link.getClientRects().length > 0}};
        }})()"#)).await.expect("automatic chat purpose");
        assert!(row["label"].as_str().unwrap().contains("Task conversation · queued"), "@{w}: {row}");
        assert!(row["text"].as_str().unwrap().starts_with("task · "), "@{w}: {row}");
        assert_eq!(row["href"], format!("#/tasks/{}", task.id));
        assert_eq!(row["visible"], true, "@{w}: {row}");
        assert_eq!(browser.eval(&page, &format!("document.querySelector('[data-talk-id=\"{chat}\"] .card-meta').textContent.includes('context not measured')")).await.unwrap(), true);
        browser.close_page(&page).await;
        let page = browser.open_page(&format!("{base}#/tasks/{}", task.id), w, h, mobile).await.expect("task page");
        browser.wait_for(&page, "!!document.querySelector('#task-flow [data-kind=start]')", Duration::from_secs(30)).await.expect("task flow");
        let link = browser.eval(&page, r#"(() => {
            const a = document.querySelector('#task-flow a[data-kind=chat]');
            if (!a) return null;
            const r = a.getBoundingClientRect();
            return {href: a.getAttribute('href'), label: a.querySelector('strong').textContent,
                visible: r.width > 0 && r.height > 0 && getComputedStyle(a).visibility === 'visible',
                fits: r.left >= 0 && r.right <= innerWidth && a.scrollWidth <= a.clientWidth};
        })()"#).await.expect("companion link");
        assert_eq!(link["href"], format!("#/chat/{chat}"), "@{w}: {link}");
        assert!(link["label"].as_str().unwrap().starts_with("Companion chat "));
        assert_eq!(link["visible"], true, "@{w}: {link}");
        assert_eq!(link["fits"], true, "@{w}: {link}");
        browser.eval(&page, "document.querySelector('#task-flow a[data-kind=chat]').click()").await.expect("open companion");
        browser.wait_for(&page, &format!("location.hash === '#/chat/{chat}' && !document.getElementById('talk-task-progress-open').hidden"), Duration::from_secs(30)).await.expect("linked chat");
        assert_eq!(browser.eval(&page, "document.getElementById('talk-h').textContent").await.unwrap(), "Create the queue chat example");
        assert_eq!(browser.eval(&page, "document.getElementById('talk-purpose-link').getAttribute('href')").await.unwrap(), format!("#/tasks/{}", task.id));
        assert_eq!(browser.eval(&page, "document.getElementById('talk-status').textContent.includes('context not measured')").await.unwrap(), true);
        browser.eval(&page, "document.getElementById('talk-task-progress-open').click()").await.expect("open related tasks");
        let back = browser.eval(&page, "document.querySelector('#talk-tasks a').getAttribute('href')").await.expect("reverse link");
        assert_eq!(back, format!("#/tasks/{}", task.id), "@{w}");
        browser.close_page(&page).await;

        let page = browser.open_page(&format!("{base}#/tasks/{}", pending.id), w, h, mobile).await.expect("pending task");
        browser.wait_for(&page, "!!document.querySelector('#task-flow [data-kind=start]')", Duration::from_secs(30)).await.expect("pending flow");
        assert_eq!(browser.eval(&page, "document.querySelector('#task-flow [data-kind=chat]') === null").await.unwrap(), true, "@{w}");
        browser.close_page(&page).await;
    }
    common::assert_no_queue_chat_spawns(&fx);
}
}

#[tokio::test]
async fn urgent_toggle_saves_in_queue_and_detail_and_reports_claim_conflicts() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP urgent toggle: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let mut task = Task::new(
        "Toggle urgent".into(),
        "Keep instruction".into(),
        fx.repo.clone(),
        Source::Human,
    );
    queue.put(&mut task).unwrap();
    let base = serve_with_client_probe(
        &home,
        queue.clone(),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
        ClientProbe::Queue,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    for width in [320, 1280] {
        let page = browser
            .open_page(&format!("{base}#/queue"), width, 900, width < 400)
            .await
            .unwrap();
        browser
            .wait_for(
                &page,
                "!!document.querySelector('.task-urgent-box button')",
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        let result = browser.eval(&page, r##"(async () => {
          const check = (ok, msg) => { if (!ok) throw new Error(msg); };
          const wait = async f => { const end = performance.now() + 5000; while (!f()) { if (performance.now() > end) throw new Error('toggle timeout'); await new Promise(r => setTimeout(r, 10)); } };
          const button = () => document.querySelector('.task-urgent-box button');
          const menu = document.querySelector('.task-action-menu'); menu.open = true;
          check(button().textContent === 'Urgent: off', 'initial saved state');
          const r = button().getBoundingClientRect();
          check(r.left >= 0 && r.right <= innerWidth, 'toggle fits viewport');
          const realFetch = window.fetch;
          let release, reached;
          const gate = new Promise(r => release = r), started = new Promise(r => reached = r);
          window.fetch = async (url, options) => { if (url.endsWith('/urgent')) { reached(); await gate; } return realFetch(url, options); };
          try {
            button().click(); await started;
            await deck.loadQueue();
            check(button().disabled, 'pending survives redraw');
            check(button().getAttribute('aria-pressed') === 'false', 'pending keeps saved state');
            release();
            await wait(() => button().getAttribute('aria-pressed') === 'true' && !button().disabled);
          } finally { release(); window.fetch = realFetch; }
          await deck.loadQueue();
          check(!document.querySelector('.tag-urgent').hidden, 'badge after save and reload');
          const id = document.querySelector('.task-card').dataset.taskId;
          location.hash = '#/tasks/' + id;
          await wait(() => document.querySelector('#task-actions-urgent button')?.getAttribute('aria-pressed') === 'true');
          document.querySelector('#task-actions-fab').click();
          const toggle = document.querySelector('#task-actions-urgent button');
          const rect = toggle.getBoundingClientRect(); check(rect.left >= 0 && rect.right <= innerWidth, 'detail toggle fits');
          toggle.click();
          await wait(() => document.querySelector('#task-actions-urgent button')?.getAttribute('aria-pressed') === 'false' && !document.querySelector('#task-actions-urgent button').disabled);
          check(!document.querySelector('#task-status .tag-urgent'), 'detail badge clears');
          return true;
        })()"##).await.unwrap();
        assert_eq!(result, true);
        assert!(!queue.get(&task.id).unwrap().urgent);
        let claim = queue.claim(&task.id).unwrap();
        let result = browser.eval(&page, r##"(async () => {
          document.querySelector('#task-actions-urgent button').click();
          const end = performance.now() + 5000;
          while (document.querySelector('#task-actions-error').hidden) {
            if (performance.now() > end) throw new Error('no refusal');
            await new Promise(r => setTimeout(r, 10));
          }
          const button = document.querySelector('#task-actions-urgent button');
          return button.getAttribute('aria-pressed') === 'false' && document.querySelector('#task-actions-error').textContent.includes('released');
        })()"##).await.unwrap();
        assert_eq!(result, true, "claim refusal preserves saved display");
        drop(claim);
        task.status = TaskStatus::Running;
        queue.put(&mut task).unwrap();
        browser
            .eval(&page, "location.hash = '#/queue'; true")
            .await
            .unwrap();
        browser
            .wait_for(
                &page,
                "document.querySelector('.task-urgent-box button')?.disabled === true",
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        task.status = TaskStatus::Queued;
        queue.put(&mut task).unwrap();
        browser.close_page(&page).await;
    }
}

#[tokio::test]
async fn queue_drag_paints_and_saves_the_insertion_boundary() {
    use serde_json::json;

    async fn pointer(
        browser: &mut cdp::Browser,
        page: &cdp::Page,
        mobile: bool,
        phase: usize,
        point: (f64, f64),
    ) {
        let (x, y) = point;
        let (method, params) = if mobile {
            let points = if phase < 2 {
                vec![json!({ "x": x, "y": y })]
            } else {
                vec![]
            };
            (
                "Input.dispatchTouchEvent",
                json!({
                    "type": (["touchStart", "touchMove", "touchEnd", "touchCancel"][phase]),
                    "touchPoints": points,
                }),
            )
        } else {
            (
                "Input.dispatchMouseEvent",
                json!({
                    "type": (["mousePressed", "mouseMoved", "mouseReleased"][phase]),
                    "x": x, "y": y, "button": "left",
                    "buttons": if phase == 2 { 0 } else { 1 }, "clickCount": 1,
                }),
            )
        };
        browser
            .call(Some(&page.session), method, params)
            .await
            .unwrap();
    }

    async fn point(
        browser: &mut cdp::Browser,
        page: &cdp::Page,
        node: &str,
        fraction: f64,
    ) -> (f64, f64) {
        let coords = browser
            .eval(
                page,
                &format!(
                    "(() => {{
            const r = ({node}).getBoundingClientRect();
            return [r.left + r.width / 2, r.top + r.height * {fraction}];
        }})()"
                ),
            )
            .await
            .unwrap();
        (coords[0].as_f64().unwrap(), coords[1].as_f64().unwrap())
    }

    async fn assert_line(
        browser: &mut cdp::Browser,
        page: &cdp::Page,
        side: &str,
        edge: (f64, f64),
    ) {
        let (x, y) = edge;
        let shot = browser
            .call(
                Some(&page.session),
                "Page.captureScreenshot",
                json!({ "format": "png" }),
            )
            .await
            .unwrap();
        let png = shot["data"].as_str().unwrap();
        let painted = browser.eval(page, &format!(r#" (async () => {{
            const image = new Image();
            image.src = 'data:image/png;base64,{png}';
            await image.decode();
            const ctx = document.createElement('canvas').getContext('2d');
            ctx.drawImage(image, -Math.round({x}), -Math.round({y}) + 5);
            const rgba = ctx.getImageData(0, 0, 1, 11).data;
            return rgba.some((r, i) => i % 4 === 0 && r >= 220 && rgba[i+1] >= 180 && rgba[i+2] <= 90);
        }})() "#)).await.unwrap();
        assert_eq!(
            painted, true,
            "no yellow pixels at the {side} edge {edge:?}"
        );
    }

    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP queue drag: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let mut ids = Vec::new();
    for i in 0..18 {
        let mut task = Task::new(
            format!("Drag task {i}"),
            "Drag fixture".into(),
            fx.repo.clone(),
            Source::Human,
        );
        task.priority = 100 - i * 5;
        queue.put(&mut task).unwrap();
        ids.push(task.id);
    }
    let mut run = RunState::new(
        fx.repo.clone(),
        "main".into(),
        "0000000".into(),
        "Review fixture".into(),
        fx.config.clone(),
    );
    run.status = RunStatus::Reviewing;
    run.save_under(&home).unwrap();
    let base = serve(
        &home,
        queue,
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    let selector = "#queue-sections details[data-key=upnext] .task-card";
    let rows = format!("document.querySelectorAll('{selector}')");
    let ordered = |ids: &[String]| {
        format!(
            "JSON.stringify(Array.from({rows}, r => r.dataset.taskId)) === '{}'",
            json!(ids)
        )
    };
    let wait = Duration::from_secs(15);

    for (width, height, mobile) in [(1280, 900, false), (390, 844, true)] {
        let page = browser
            .open_page(&format!("{base}#/queue"), width, height, mobile)
            .await
            .unwrap();
        // Rows are shorter than the auto-scroll zone and all fit one pane. Tall
        // ones make the list scroll and let a clipped row be hit outside it.
        browser
            .call(
                Some(&page.session),
                "Page.addScriptToEvaluateOnNewDocument",
                json!({ "source": "document.addEventListener('DOMContentLoaded', () => { \
                    const style = document.createElement('style'); \
                    style.textContent = '#queue-sections .task-card { min-height: 130px; }'; \
                    document.head.append(style); });" }),
            )
            .await
            .unwrap();
        browser
            .call(Some(&page.session), "Page.reload", json!({}))
            .await
            .unwrap();
        browser
            .wait_for(
                &page,
                &format!("{rows}[0]?.offsetHeight >= 130 && {}", ordered(&ids)),
                wait,
            )
            .await
            .unwrap();
        let scroller = if mobile {
            "document.scrollingElement"
        } else {
            "document.querySelector('#view-queue')"
        };
        let scroll_top = format!("{scroller}.scrollTop");
        let source = format!("{rows}[0].querySelector('.reorder-handle')");
        let third = format!("{rows}[2]");
        let center = format!("{rows}[1].scrollIntoView({{block:'center'}})");
        browser.eval(&page, &center).await.unwrap();
        let start = point(&mut browser, &page, &source, 0.5).await;
        pointer(&mut browser, &page, mobile, 0, start).await;
        for (side, fraction, boundary) in [("before", 0.25, 0.0), ("after", 0.75, 1.0)] {
            let target = point(&mut browser, &page, &third, fraction).await;
            pointer(&mut browser, &page, mobile, 1, target).await;
            browser
                .wait_for(&page, &format!("{third}.dataset.drop === '{side}'"), wait)
                .await
                .unwrap_or_else(|error| panic!("{width}px at {target:?}: {error}"));
            assert_eq!(browser.eval(&page, &ordered(&ids)).await.unwrap(), true);
            let edge = point(&mut browser, &page, &third, boundary).await;
            assert_line(&mut browser, &page, side, edge).await;
        }
        let target = point(&mut browser, &page, &third, 0.75).await;
        pointer(&mut browser, &page, mobile, 2, target).await;
        ids[..3].rotate_left(1);
        browser.wait_for(&page, &ordered(&ids), wait).await.unwrap();

        browser
            .call(Some(&page.session), "Page.reload", json!({}))
            .await
            .unwrap();
        browser.wait_for(&page, &ordered(&ids), wait).await.unwrap();
        browser.eval(&page, &center).await.unwrap();
        let start = point(&mut browser, &page, &source, 0.5).await;
        let target = point(&mut browser, &page, &third, 0.75).await;
        pointer(&mut browser, &page, mobile, 0, start).await;
        pointer(&mut browser, &page, mobile, 1, target).await;
        browser
            .wait_for(&page, &format!("{third}.dataset.drop === 'after'"), wait)
            .await
            .unwrap();
        let fourth = format!("{rows}[3]");
        browser
            .eval(
                &page,
                &format!(
                    "{scroll_top} += {fourth}.getBoundingClientRect().top - {third}.getBoundingClientRect().top"
                ),
            )
            .await
            .unwrap();
        browser
            .wait_for(&page, &format!("{fourth}.dataset.drop === 'after'"), wait)
            .await
            .unwrap();
        let outside = (1.0, target.1);
        pointer(&mut browser, &page, mobile, 1, outside).await;
        let clear = "!document.querySelector('#queue-sections [data-drop]')";
        browser.wait_for(&page, clear, wait).await.unwrap();
        pointer(&mut browser, &page, mobile, 2, outside).await;

        let bottom = if mobile {
            "document.querySelector('.dock').getBoundingClientRect().top"
        } else {
            "document.querySelector('#view-queue').getBoundingClientRect().bottom"
        };
        let clipped = format!("{rows}[7]");
        browser
            .eval(
                &page,
                &format!(
                    "{scroll_top} += {clipped}.getBoundingClientRect().bottom - ({bottom} + 6)"
                ),
            )
            .await
            .unwrap();
        let handle = format!("{rows}[5].querySelector('.reorder-handle')");
        let start = point(&mut browser, &page, &handle, 0.5).await;
        let target = point(&mut browser, &page, &clipped, 0.53).await;
        let (x, y) = target;
        assert_eq!(
            browser
                .eval(&page, &format!(
                    "{y} < {bottom} - 48 && {clipped}.getBoundingClientRect().bottom > {bottom} && {clipped}.contains(document.elementFromPoint({x}, {y}))"
                ))
                .await
                .unwrap(),
            true,
            "{width}px: pointer must hit the visible lower half outside the auto-scroll zone"
        );
        pointer(&mut browser, &page, mobile, 0, start).await;
        browser
            .wait_for(
                &page,
                "!!document.querySelector('#queue-sections .row-dragging')",
                wait,
            )
            .await
            .unwrap();
        pointer(&mut browser, &page, mobile, 1, target).await;
        assert_eq!(
            browser.eval(&page, clear).await.unwrap(),
            true,
            "{width}px: clipped boundary was offered"
        );
        pointer(&mut browser, &page, mobile, 2, target).await;
        let unchanged = format!("!{handle}.disabled && ({})", ordered(&ids));
        assert_eq!(browser.eval(&page, &unchanged).await.unwrap(), true);
        browser
            .call(Some(&page.session), "Page.reload", json!({}))
            .await
            .unwrap();
        browser.wait_for(&page, &ordered(&ids), wait).await.unwrap();

        browser.eval(&page, &center).await.unwrap();
        let start = point(&mut browser, &page, &source, 0.5).await;
        let top = browser.eval(&page, &scroll_top).await.unwrap();
        let y = browser
            .eval(&page, &format!("{bottom} - 20"))
            .await
            .unwrap()
            .as_f64()
            .unwrap();
        pointer(&mut browser, &page, mobile, 0, start).await;
        pointer(&mut browser, &page, mobile, 1, (start.0, y)).await;
        let scrolled = format!(
            "{scroll_top} > {top} + 140 && Array.from({rows}).slice(3).some(row => row.dataset.drop)"
        );
        browser.wait_for(&page, &scrolled, wait).await.unwrap();
        if mobile {
            pointer(&mut browser, &page, mobile, 3, (start.0, y)).await;
        } else {
            browser.call(Some(&page.session), "Input.dispatchKeyEvent", json!({
                "type": "keyDown", "key": "Escape", "code": "Escape", "windowsVirtualKeyCode": 27,
            })).await.unwrap();
            pointer(&mut browser, &page, mobile, 2, (start.0, y)).await;
        }
        browser
            .wait_for(
                &page,
                &format!("{clear} && !document.querySelector('#queue-sections .row-dragging')"),
                wait,
            )
            .await
            .unwrap();
        assert_eq!(browser.eval(&page, &ordered(&ids)).await.unwrap(), true);
        browser
            .call(Some(&page.session), "Page.reload", json!({}))
            .await
            .unwrap();
        browser.wait_for(&page, &ordered(&ids), wait).await.unwrap();
        if !mobile {
            browser
                .eval(&page, &format!("{source}.focus()"))
                .await
                .unwrap();
            browser
                .call(
                    Some(&page.session),
                    "Input.dispatchKeyEvent",
                    json!({ "type": "keyDown", "key": "ArrowDown", "code": "ArrowDown", "windowsVirtualKeyCode": 40 }),
                )
                .await
                .unwrap();
            ids.swap(0, 1);
            browser.wait_for(&page, &ordered(&ids), wait).await.unwrap();
            assert_eq!(
                browser
                    .eval(
                        &page,
                        &format!(
                            "document.activeElement === {rows}[1].querySelector('.reorder-handle')"
                        )
                    )
                    .await
                    .unwrap(),
                true
            );
        }

        browser
            .eval(&page, "location.hash = '#/runs'")
            .await
            .unwrap();
        browser
            .wait_for(
                &page,
                "!!document.querySelector('#runs-sections a.card')",
                wait,
            )
            .await
            .unwrap();
        let controls = "#runs-sections .reorder-handle, #runs-sections summary button";
        assert_eq!(
            browser
                .eval(&page, &format!("!document.querySelector('{controls}')"))
                .await
                .unwrap(),
            true
        );
        browser.close_page(&page).await;
        eprintln!("queue drag verified at {width}px (touch={mobile})");
    }

    // The same at the height the rows ship with: several fit inside the
    // auto-scroll zone, so a drop and a scroll must work on short rows too.
    for (width, height, mobile) in [(1280, 600, false), (390, 700, true)] {
        let page = browser
            .open_page(&format!("{base}#/queue"), width, height, mobile)
            .await
            .unwrap();
        browser.wait_for(&page, &ordered(&ids), wait).await.unwrap();
        let source = format!("{rows}[0].querySelector('.reorder-handle')");
        let third = format!("{rows}[2]");
        let facts = browser
            .eval(
                &page,
                &format!(
                    "(() => {{ const h = {source}.getBoundingClientRect(), r = {rows}[0].getBoundingClientRect(); \
                     return {{ handle: h.width, left: h.left, row: r.height, \
                       fine: matchMedia('(hover: hover) and (pointer: fine)').matches, \
                       menu: {rows}[0].querySelector('.task-action-menu > summary').getBoundingClientRect().width }}; }})()"
                ),
            )
            .await
            .unwrap();
        // Two lines; on a phone the one remaining button does not add a third.
        // A split list on a wide touch screen (headless Linux has no mouse)
        // gives its 44px controls a line of their own.
        let fine = facts["fine"] == true;
        let limit = if mobile || fine { 80.0 } else { 130.0 };
        assert!(facts["row"].as_f64().unwrap() < limit, "{width}px: {facts}");
        assert!(facts["left"].as_f64().unwrap() >= 0.0, "{width}px: {facts}");
        if !fine {
            assert!(facts["handle"].as_f64().unwrap() >= 44.0, "{facts}");
            assert!(facts["menu"].as_f64().unwrap() >= 44.0, "{facts}");
        }

        let start = point(&mut browser, &page, &source, 0.5).await;
        let target = point(&mut browser, &page, &third, 0.75).await;
        pointer(&mut browser, &page, mobile, 0, start).await;
        pointer(&mut browser, &page, mobile, 1, target).await;
        browser
            .wait_for(&page, &format!("{third}.dataset.drop === 'after'"), wait)
            .await
            .unwrap_or_else(|error| panic!("{width}px short rows: {error}"));
        pointer(&mut browser, &page, mobile, 2, target).await;
        ids[..3].rotate_left(1);
        browser.wait_for(&page, &ordered(&ids), wait).await.unwrap();

        browser
            .call(Some(&page.session), "Page.reload", json!({}))
            .await
            .unwrap();
        browser.wait_for(&page, &ordered(&ids), wait).await.unwrap();
        let (scroller, bottom) = if mobile {
            (
                "document.scrollingElement",
                "document.querySelector('.dock').getBoundingClientRect().top",
            )
        } else {
            (
                "document.querySelector('#view-queue')",
                "document.querySelector('#view-queue').getBoundingClientRect().bottom",
            )
        };
        let start = point(&mut browser, &page, &source, 0.5).await;
        let y = browser
            .eval(&page, &format!("{bottom} - 20"))
            .await
            .unwrap()
            .as_f64()
            .unwrap();
        pointer(&mut browser, &page, mobile, 0, start).await;
        pointer(&mut browser, &page, mobile, 1, (start.0, y)).await;
        browser
            .wait_for(
                &page,
                &format!(
                    "{scroller}.scrollTop > 60 && Array.from({rows}).slice(3).some(row => row.dataset.drop)"
                ),
                wait,
            )
            .await
            .unwrap_or_else(|error| panic!("{width}px short rows never scrolled: {error}"));
        if mobile {
            pointer(&mut browser, &page, mobile, 3, (start.0, y)).await;
        } else {
            browser.call(Some(&page.session), "Input.dispatchKeyEvent", json!({
                "type": "keyDown", "key": "Escape", "code": "Escape", "windowsVirtualKeyCode": 27,
            })).await.unwrap();
            pointer(&mut browser, &page, mobile, 2, (start.0, y)).await;
        }
        browser
            .wait_for(
                &page,
                "!document.querySelector('#queue-sections :is([data-drop], .row-dragging)')",
                wait,
            )
            .await
            .unwrap();
        assert_eq!(browser.eval(&page, &ordered(&ids)).await.unwrap(), true);
        browser.close_page(&page).await;
    }
}

#[tokio::test]
async fn completion_audit_discard_and_reopen_controls_work_at_phone_and_desktop_widths() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP completion audit controls: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let base = serve(
        &home,
        queue.clone(),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.unwrap();
    for width in [320, 1280] {
        let mut run = RunState::new(
            fx.repo.clone(),
            "main".into(),
            "abc".into(),
            "Unfinished work".into(),
            fx.config.clone(),
        );
        run.status = RunStatus::Failed;
        run.save_under(&home).unwrap();
        let mut task = Task::new(
            "Audit completion controls".into(),
            "Retain the unsuccessful run".into(),
            fx.repo.clone(),
            Source::Human,
        );
        task.runs.push(run.id.clone());
        task.hold_manual(Some("Owner review pending".into()));
        task.last_error = Some("Failed execution retained".into());
        queue.put(&mut task).unwrap();
        let page = browser
            .open_page(
                &format!("{base}#/tasks/{}", task.id),
                width,
                900,
                width < 400,
            )
            .await
            .unwrap();
        browser
            .wait_for(
                &page,
                "!!document.querySelector('#task-actions-done button')",
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        let result = browser.eval(&page, r##"(async () => {
          const check = (ok, msg) => { if (!ok) throw new Error(msg); };
          const wait = async f => { const end = performance.now() + 10000; while (!f()) { if (performance.now() > end) throw new Error('completion control timeout'); await new Promise(r => setTimeout(r, 20)); } };
          const box = () => document.querySelector('#task-actions-done');
          const buttons = () => [...box().querySelectorAll('button')];
          const input = () => box().querySelector('input[type=text]');
          const confirm = () => buttons().find(b => /Yes, mark done|Yes, close and discard|^Reopen to Held$/.test(b.textContent));
          const type = value => { input().value = value; input().dispatchEvent(new Event('input', { bubbles: true })); };
          const fits = node => { const r = node.getBoundingClientRect(); return r.width > 0 && r.left >= 0 && r.right <= innerWidth + 1; };
          document.querySelector('#task-actions-fab').click();
          buttons()[0].click();
          check(fits(input()) && fits(confirm()), 'completion controls fit viewport');
          type('Owner cancelled unfinished work');
          confirm().click();
          await wait(() => box().textContent.includes('Yes, close and discard') && !confirm().disabled);
          check(document.querySelector('#task-status .chip')?.dataset.status !== 'done', 'unmerged closure refused without discard');
          check(box().textContent.includes('use --discard'), 'discard confirmation shows retained run evidence');
          check(input().value === 'Owner cancelled unfinished work', 'reason survives discard confirmation');
          check(fits(input()) && fits(confirm()), 'discard confirmation fits viewport');
          confirm().click();
          await wait(() => document.querySelector('#task-completions .task-completion-events li') && box().textContent.includes('Reopen to Held'));
          const audit = document.querySelector('#task-completions');
          check(audit.textContent.includes('web'), 'audit actor');
          check(audit.textContent.includes('Owner cancelled unfinished work'), 'audit reason');
          check(audit.textContent.includes('Prior task state: held'), 'audit prior state');
          check(audit.textContent.includes('Prior hold reason: Owner review pending'), 'prior hold survives closure');
          check(audit.textContent.includes('Prior error: Failed execution retained'), 'prior failure survives closure');
          check(audit.textContent.includes('failed') && audit.textContent.includes('Occurrence:'), 'audit run state and occurrence');
          check(audit.textContent.includes('(discard)'), 'audit explicit discard');
          buttons()[0].click();
          confirm().click();
          check(document.querySelector('#task-actions-error').textContent.includes('Give a reason'), 'reopening requires reason');
          type('Premature completion');
          check(fits(input()) && fits(confirm()), 'reopen controls fit viewport');
          confirm().click();
          await wait(() => document.querySelectorAll('#task-completions .task-completion-events li').length === 2 && document.querySelector('#task-actions-hold').textContent.includes('Release'));
          check(document.querySelector('#task-status .chip')?.dataset.status === 'held', 'reopened to Held rather than queued');
          check(audit.textContent.includes('Reopened to Held') && audit.textContent.includes('Premature completion'), 'reopen audit remains visible');
          document.querySelector('#task-actions-sheet').close();
          audit.scrollIntoView({ block: 'center' });
          check(fits(audit), 'audit fits viewport');
          check(document.documentElement.scrollWidth <= document.documentElement.clientWidth, 'no horizontal spill');
          return true;
        })()"##).await.unwrap_or_else(|error| panic!("@{width}px: {error}"));
        assert_eq!(result, true);
        let saved = queue.get(&task.id).unwrap();
        assert_eq!(saved.status, TaskStatus::Held);
        assert_eq!(saved.completion_history.len(), 2);
        assert_eq!(
            saved.completion_history[0].run.as_ref().unwrap().status,
            Some(RunStatus::Failed)
        );
        assert_ne!(
            saved.completion_history[0].occurrence,
            saved.completion_history[1].occurrence
        );
        let events: Vec<_> = browser
            .take_events(&page.session)
            .into_iter()
            .filter(|event| {
                !(event["method"] == "Log.entryAdded"
                    && event["params"]["entry"]["source"] == "network"
                    && event["params"]["entry"]["url"]
                        .as_str()
                        .is_some_and(|url| url.ends_with("/done"))
                    && event["params"]["entry"]["text"]
                        .as_str()
                        .is_some_and(|text| text.contains("400")))
            })
            .collect();
        if let Some(problem) = console_problems(&events).into_iter().next() {
            panic!("@{width}px: {problem}");
        }
        browser.close_page(&page).await;
    }
}

#[tokio::test]
async fn completion_discard_displays_unknown_historical_outcomes() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP unknown completion evidence: no Chrome");
        return;
    };
    let fx = common::fixture(common::home_lock().await, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let base = serve(
        &home,
        queue.clone(),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.unwrap();
    for width in [320, 1280] {
        let mut task = Task::new(
            "Discard with unknown history".into(),
            "Retain unknown evidence".into(),
            fx.repo.clone(),
            Source::Human,
        );
        task.runs.push("missing-history".into());
        task.hold_manual(Some("History unavailable".into()));
        queue.put(&mut task).unwrap();
        let page = browser
            .open_page(
                &format!("{base}#/tasks/{}", task.id),
                width,
                900,
                width < 400,
            )
            .await
            .unwrap();
        browser
            .wait_for(
                &page,
                "!!document.querySelector('#task-actions-done button')",
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        browser.eval(&page, r##"(async () => {
          const wait = async f => { const end = performance.now() + 10000; while (!f()) { if (performance.now() > end) throw new Error('discard timeout'); await new Promise(r => setTimeout(r, 20)); } };
          const box = document.querySelector('#task-actions-done');
          const confirm = () => [...box.querySelectorAll('button')].find(b => /Yes, mark done|Yes, close and discard/.test(b.textContent));
          document.querySelector('#task-actions-fab').click();
          box.querySelector('button').click();
          const input = box.querySelector('input[type=text]');
          input.value = 'Discard despite unknown history';
          input.dispatchEvent(new Event('input', { bubbles: true }));
          confirm().click();
          await wait(() => box.textContent.includes('Yes, close and discard') && !confirm().disabled);
          confirm().click();
          await wait(() => document.querySelector('#task-status .chip')?.dataset.status === 'done');
          const audit = document.querySelector('#task-completions');
          if (!audit.textContent.includes('Retained outcome unavailable: run missing-history: outcome unknown')) throw new Error('unknown evidence absent');
          if (document.documentElement.scrollWidth > document.documentElement.clientWidth) throw new Error('audit overflow');
          return true;
        })()"##).await.unwrap();
        let saved = queue.get(&task.id).unwrap();
        assert!(saved.completion_history[0].unavailable_runs[0].contains("missing-history"));
        browser.close_page(&page).await;
    }
}

/// `Task::urgent` shows as an URGENT tag on the Queue card and the task page,
/// whatever the priority or status; a non-urgent task never carries one.
#[tokio::test]
async fn urgent_tasks_carry_a_visible_badge() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI is set but no Chrome/Chromium was found (set MAGI_CHROME)"
        );
        eprintln!("SKIP web_render: no Chrome/Chromium found (set MAGI_CHROME to run it)");
        return;
    };

    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let talks = Talks::at(home.join("talks"));

    let mut seeded = Vec::new();
    for (title, status, urgent, priority) in [
        ("Urgent queued task", TaskStatus::Queued, true, 0),
        ("Urgent held task", TaskStatus::Held, true, 0),
        ("Plain boosted task", TaskStatus::Queued, false, 1),
    ] {
        let mut t = Task::new(
            title.to_owned(),
            format!("Instruction for: {title}"),
            fx.repo.clone(),
            Source::Human,
        );
        t.status = status;
        t.urgent = urgent;
        t.priority = priority;
        if status == TaskStatus::Held {
            t.hold_reason = Some("held by hand".to_owned());
        }
        queue.put(&mut t).expect("seed task");
        seeded.push((t.id.clone(), title, urgent));
    }

    let base = serve(&home, queue, talks, home.join("runs"), &fx.repo).await;
    let mut browser = cdp::Browser::launch(&chrome)
        .await
        .unwrap_or_else(|e| panic!("could not start Chrome at {}: {e}", chrome.display()));
    for &(w, h, mobile) in &VIEWPORTS {
        let page = browser
            .open_page(&format!("{base}#/queue"), w, h, mobile)
            .await
            .expect("open queue");
        browser
            .wait_for(
                &page,
                "document.querySelectorAll('.task-card').length >= 3",
                Duration::from_secs(30),
            )
            .await
            .unwrap_or_else(|e| panic!("queue @{w}px: {e}"));
        for (_, title, urgent) in &seeded {
            let out = browser
                .eval(
                    &page,
                    &format!(
                        "(() => {{ const c = [...document.querySelectorAll('.task-card')].find((e) => \
                           e.querySelector('.card-title')?.textContent === {title:?}); \
                           if (!c) return null; \
                           const vis = (e) => !!e && e.getClientRects().length > 0; \
                           const u = c.querySelector('.tag-urgent'); \
                           return {{ urgent: vis(u), text: u ? getComputedStyle(u).textTransform + ':' + u.textContent : '', \
                             chip: vis(c.querySelector('.chip')) }}; }})()"
                    ),
                )
                .await
                .expect("read card");
            let tag = format!("@{w}px {title}: {out}");
            assert!(!out.is_null(), "{tag}");
            assert_eq!(out["urgent"], *urgent, "{tag}");
            if *urgent {
                assert_eq!(out["text"], "uppercase:urgent", "{tag}");
            }
            assert_eq!(out["chip"], true, "{tag}");
        }
        browser.close_page(&page).await;

        for (id, title, urgent) in &seeded {
            let page = browser
                .open_page(&format!("{base}#/tasks/{id}"), w, h, mobile)
                .await
                .expect("open task");
            browser
                .wait_for(
                    &page,
                    "!!document.querySelector('#task-status .chip')",
                    Duration::from_secs(30),
                )
                .await
                .unwrap_or_else(|e| panic!("task @{w}px: {e}"));
            let out = browser
                .eval(
                    &page,
                    "(() => { const u = document.querySelectorAll('#task-status .tag-urgent'); \
                       return { count: u.length, visible: u.length > 0 && u[0].getClientRects().length > 0 }; })()",
                )
                .await
                .expect("read task");
            let tag = format!("task @{w}px {title}: {out}");
            assert_eq!(out["count"], u64::from(*urgent), "{tag}");
            assert_eq!(out["visible"], *urgent, "{tag}");
            browser.close_page(&page).await;
        }
    }
}

#[tokio::test]
async fn blocked_run_header_shows_the_failed_gate_reason() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "CI requires Chrome");
        eprintln!("SKIP web_render: no Chrome/Chromium found");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let mut run = RunState::new(
        fx.repo.clone(),
        "main".into(),
        "abc".into(),
        "Failed gate".into(),
        fx.config.clone(),
    );
    run.status = RunStatus::Blocked;
    run.gate_ran = true;
    run.gate.push(magi::run::CommandOutcome {
        command: "cargo make check".into(),
        code: Some(1),
        output_tail: "failures:\n    web::tests::talks_report_independent_thinking_claims_and_queue_a_second_message\n\ntest result: FAILED. 1813 passed; 1 failed; 0 ignored;".into(),
        duration_ms: 0,
        resource_blocked: false,
        ..Default::default()
    });
    run.save_under(&home).unwrap();
    let base = serve(
        &home,
        Queue::at(home.join("queue")),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.unwrap();
    for (width, height, mobile) in [(1280, 900, false), (390, 844, true)] {
        let page = browser
            .open_page(&format!("{base}#/runs/{}", run.id), width, height, mobile)
            .await
            .unwrap();
        browser
            .wait_for(
                &page,
                "!!document.querySelector('#run-status .run-stop-reason')",
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        let result = browser
            .eval(
                &page,
                r#"(() => {
            const reason = document.querySelector('#run-status .run-stop-reason');
            const style = getComputedStyle(reason);
            return {
                text: reason.textContent, title: reason.title,
                previous: reason.previousElementSibling.textContent,
                oneLine: style.whiteSpace === 'nowrap' && style.textOverflow === 'ellipsis',
                visible: reason.getBoundingClientRect().width > 0,
                genericNote: !!document.querySelector('#run-status .card-note')
            };
        })()"#,
            )
            .await
            .unwrap();
        let expected = "Gate failed: cargo make check — web::tests::talks_report_independent_thinking_claims_and_queue_a_second_message (1 failed)";
        assert_eq!(result["text"], expected);
        assert_eq!(result["title"], expected);
        assert!(
            result["previous"]
                .as_str()
                .unwrap()
                .to_lowercase()
                .contains("blocked")
        );
        assert_eq!(result["oneLine"], true);
        assert_eq!(result["visible"], true);
        assert_eq!(result["genericNote"], false);
        browser.close_page(&page).await;
    }
}

/// The run detail: tabs live in the hash and survive a live refresh, the
/// landing panel never prints a null child, the deliberation strip is slim and
/// the list pane has no nested scroller. Checked at both widths, in both themes.
#[tokio::test]
async fn run_detail_tabs_landing_and_strip_hold_at_both_widths_and_themes() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI is set but no Chrome/Chromium was found (set MAGI_CHROME)"
        );
        eprintln!("SKIP web_render: no Chrome/Chromium found (set MAGI_CHROME to run it)");
        return;
    };

    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let talks = Talks::at(home.join("talks"));

    let id = "20260901-000009-cc09";
    let mut run = RunState::new(
        fx.repo.clone(),
        "main".to_owned(),
        "0000000".to_owned(),
        "Merged run with no fix round and no follow-up".to_owned(),
        fx.config.clone(),
    );
    run.id = id.to_owned();
    run.status = RunStatus::Merged;
    run.pr = Some(magi::run::PrRecord {
        url: "https://github.com/example/repo/pull/7".to_owned(),
        number: 7,
        state: "merged".to_owned(),
        checks: "green".to_owned(),
        round: 0,
        rounds: 3,
        red_at_merge: Vec::new(),
    });
    run.event("implement", "candidate A started");
    run.event("implement", "candidate B started");
    run.event("judge", "ranking in");
    run.advice = Some(magi::advise::Advice {
        records: (1..=3)
            .map(|n| {
                magi::advise::AdvisorRecord::failed(n, format!("agent-{n}"), "no proposal".into())
            })
            .collect(),
        synthesis: Some("A blended brief.".to_owned()),
    });
    run.judgements = vec![magi::run::Judgement {
        judge: 1,
        seat: "judge-1".to_owned(),
        agent: "agent-1".to_owned(),
        ranking: vec!['A', 'B'],
        reasons: std::collections::BTreeMap::new(),
        strengths: std::collections::BTreeMap::new(),
        confidence: Some(8),
        order: vec![0, 1],
        failed: None,
        duration_ms: 100,
    }];
    run.tally = Some(magi::run::Tally {
        first_choice: [('A', 1)].into_iter().collect(),
        borda: [('A', 2)].into_iter().collect(),
        winner: 'A',
        unanimous_initial: true,
        deliberated: true,
        changed_votes: 0,
        unanimous_final: true,
        judges: 1,
        present: 1,
        quorum: 1,
        met_quorum: true,
        rankings: 1,
        uncontested: None,
        tie_break: None,
    });
    run.deliberation = vec![
        magi::run::DeliberationRound {
            round: 1,
            turns: vec![
                magi::run::DeliberationTurn {
                    judge: 1,
                    agent: "agent-1".to_owned(),
                    body: "I strongly back candidate **A** <script id=\"injected-delib\"></script> with clean changes.".to_owned(),
                    tentative: Some('A'),
                },
            ],
        },
    ];
    run.reviews.push(
        serde_json::from_value(serde_json::json!({
            "round": 1, "head": "abcdef0", "answered": 3, "expected": 4,
            "reviews": [
                {"reviewer": 1, "agent": "reviewer-1", "vote": "approve", "summary": "**Sound** implementation"},
                {"reviewer": 2, "agent": "reviewer-2", "vote": "approve_with_findings"},
                {"reviewer": 3, "agent": "reviewer-3", "vote": "reject"},
                {"reviewer": 4, "agent": "reviewer-4", "failed": "timed out"}
            ],
            "e2e": [{"command": "check", "code": 1, "duration_ms": 1,
                "output_tail": "<script>raw output</script>\nsecond line"}]
        }))
        .expect("report review"),
    );
    run.save_under(&home).expect("seed run");

    let base = serve(&home, queue, talks, home.join("runs"), &fx.repo).await;
    let mut browser = cdp::Browser::launch(&chrome)
        .await
        .unwrap_or_else(|e| panic!("could not start Chrome at {}: {e}", chrome.display()));
    let w = Duration::from_secs(30);

    for (width, height, mobile) in [(1280u32, 900u32, false), (390, 844, true)] {
        for theme in ["light", "dark"] {
            let tag = format!("run detail @{width}px {theme}");
            let page = browser
                .open_page(&format!("{base}#/runs/{id}"), width, height, mobile)
                .await
                .unwrap_or_else(|e| panic!("{tag}: open: {e}"));
            // The page may still be mid-navigation, with no root element yet.
            browser
                .wait_for(&page, "!!document.documentElement", w)
                .await
                .unwrap_or_else(|e| panic!("{tag}: document never ready: {e}"));
            browser
                .eval(
                    &page,
                    &format!("document.documentElement.dataset.theme = '{theme}'; true"),
                )
                .await
                .unwrap();
            browser
                .wait_for(&page, "!!document.querySelector('#run-land .land-top')", w)
                .await
                .unwrap_or_else(|e| panic!("{tag}: land never rendered: {e}"));

            // No text node anywhere in the landing panel may be a bare
            // null / undefined.
            let bare = browser
                .eval(
                    &page,
                    "(() => { const out = []; const walk = document.createTreeWalker(\
                     document.getElementById('run-land'), NodeFilter.SHOW_TEXT); \
                     while (walk.nextNode()) { const t = walk.currentNode.textContent.trim(); \
                     if (t === 'null' || t === 'undefined') out.push(t); } return out; })()",
                )
                .await
                .unwrap();
            assert_eq!(bare, serde_json::json!([]), "{tag}: stringified child");

            // The deliberation strip is slim.
            let strip = browser
                .eval(
                    &page,
                    "document.getElementById('advise-strip').getBoundingClientRect().height",
                )
                .await
                .unwrap();
            let strip = strip.as_f64().unwrap_or(f64::MAX);
            assert!(strip > 0.0 && strip < 120.0, "{tag}: strip height {strip}");
            assert_eq!(
                browser
                    .eval(
                        &page,
                        "document.querySelectorAll('#view-run svg.advise, #advise-converge').length"
                    )
                    .await
                    .unwrap(),
                0
            );

            // The Report tab shows the report and hides the overview.
            browser
                .eval(
                    &page,
                    &format!("location.hash = '#/runs/{id}/report'; true"),
                )
                .await
                .unwrap();
            browser
                .wait_for(
                    &page,
                    "(() => { const r = document.querySelector('#run-report-cards .rcard'); \
                     return !!r && r.offsetParent !== null; })()",
                    w,
                )
                .await
                .unwrap_or_else(|e| panic!("{tag}: report tab: {e}"));
            // The structured view is what the tab opens on; the raw text is one
            // toggle away and the cards stay inside the list pane.
            let cards = browser
                .eval(
                    &page,
                    "(() => { const box = document.getElementById('run-report-cards'); \
                     const b = box.getBoundingClientRect(); \
                     const sums = [...box.querySelectorAll('.rcard-sum')]; \
                     return { raw_hidden: document.getElementById('run-report').hidden, \
                              n: sums.length, \
                              titles: sums.every((s) => s.querySelector('.rcard-title').textContent.trim() !== ''), \
                              inside: sums.every((s) => s.getBoundingClientRect().right <= b.right + 1) }; })()",
                )
                .await
                .unwrap();
            assert_eq!(cards["raw_hidden"], true, "{tag}: {cards}");
            assert_eq!(cards["titles"], true, "{tag}: {cards}");
            assert_eq!(cards["inside"], true, "{tag}: card spills out: {cards}");
            assert!(cards["n"].as_u64().unwrap_or(0) >= 1, "{tag}: {cards}");
            let report_facts = browser
                .eval(
                    &page,
                    r#"(() => {
                const box = document.getElementById('run-report-cards');
                const badges = [...box.querySelectorAll('.tag')];
                const tone = text => badges.find(b => b.textContent.startsWith(text))?.dataset.tone;
                const first = box.querySelector('.rcard-title').textContent;
                const output = [...box.querySelectorAll('.rout')].find(d => d.textContent.includes('raw output'));
                return { first, approve: tone('approve '), caution: tone('approve w/ findings'),
                    reject: tone('reject'), missing: tone('no vote'),
                    collapsed: !!output && !output.open,
                    literal: !!output && output.querySelector('pre').textContent.includes('<script>'),
                    markdown: !!box.querySelector('.rturn-body strong'),
                    inside: box.scrollWidth <= box.clientWidth + 1 };
            })()"#,
                )
                .await
                .unwrap();
            assert_eq!(report_facts["first"], "tally", "{tag}: {report_facts}");
            assert_eq!(report_facts["approve"], "teal", "{tag}: {report_facts}");
            assert_eq!(report_facts["caution"], "warn", "{tag}: {report_facts}");
            assert_eq!(report_facts["reject"], "rust", "{tag}: {report_facts}");
            assert_eq!(report_facts["missing"], "warn", "{tag}: {report_facts}");
            for key in ["collapsed", "literal", "markdown", "inside"] {
                assert_eq!(report_facts[key], true, "{tag}: {report_facts}");
            }
            assert_eq!(
                browser
                    .eval(
                        &page,
                        r#"(() => {
                const output = [...document.querySelectorAll('#run-report-cards .rout')]
                    .find(d => d.textContent.includes('raw output'));
                output.querySelector('summary').click();
                const pre = output.querySelector('pre');
                return output.open && pre.getBoundingClientRect().width > 0
                    && pre.getBoundingClientRect().right <= document.documentElement.clientWidth;
            })()"#,
                    )
                    .await
                    .unwrap(),
                true,
                "{tag}: output expands inside viewport"
            );

            // The judging section rendered deliberation turns with judge 1.
            let has_judge_turn = browser
                .eval(
                    &page,
                    "(() => { const titles = [...document.querySelectorAll('#run-report-cards .rcard-title')]; \
                     return titles.some((t) => t.textContent.includes('judge 1')); })()",
                )
                .await
                .unwrap();
            assert_eq!(has_judge_turn, true, "{tag}: judging turn title rendered");

            // Raw HTML in deliberation turn bodies must not be executed as DOM elements.
            let injected_script = browser
                .eval(&page, "document.getElementById('injected-delib') !== null")
                .await
                .unwrap();
            assert_eq!(
                injected_script, false,
                "{tag}: raw HTML script must not be in DOM"
            );

            browser
                .eval(
                    &page,
                    "document.getElementById('report-raw-toggle').click(); true",
                )
                .await
                .unwrap();
            assert_eq!(
                browser
                    .eval(
                        &page,
                        "!document.getElementById('run-report').hidden && document.getElementById('run-report-cards').hidden"
                    )
                    .await
                    .unwrap(),
                true,
                "{tag}: the Raw toggle shows the text report"
            );
            assert_eq!(
                browser
                    .eval(
                        &page,
                        r#"(() => {
                const button = document.getElementById('wrap-toggle');
                const before = document.getElementById('run-report').dataset.wrap;
                button.click();
                return !button.hidden && document.getElementById('run-report').dataset.wrap !== before;
            })()"#,
                    )
                    .await
                    .unwrap(),
                true,
                "{tag}: Raw wrap toggles"
            );
            browser
                .eval(
                    &page,
                    "document.getElementById('report-raw-toggle').click(); true",
                )
                .await
                .unwrap();
            let problems = console_problems(&browser.take_events(&page.session));
            assert!(problems.is_empty(), "{tag}: console: {problems:?}");
            assert_eq!(
                browser
                    .eval(
                        &page,
                        "document.getElementById('run-tabpanel-overview').hidden"
                    )
                    .await
                    .unwrap(),
                true,
                "{tag}"
            );

            // A live refresh must leave the tab alone.
            browser
                .eval(&page, "fetch('/api/runs').then(() => true)")
                .await
                .unwrap();
            browser.settle(Duration::from_millis(400)).await.unwrap();
            let after = browser
                .eval(
                    &page,
                    "({ hash: location.hash, report: !document.getElementById('run-tabpanel-report').hidden, \
                        sel: document.getElementById('run-tab-report').getAttribute('aria-selected') })",
                )
                .await
                .unwrap();
            assert_eq!(after["hash"], format!("#/runs/{id}/report"), "{tag}");
            assert_eq!(after["report"], true, "{tag}");
            assert_eq!(after["sel"], "true", "{tag}");

            // Timeline: grouped by node.
            browser
                .eval(
                    &page,
                    &format!("location.hash = '#/runs/{id}/timeline'; true"),
                )
                .await
                .unwrap();
            browser
                .wait_for(
                    &page,
                    "document.querySelectorAll('#run-events .tl-group').length === 2",
                    w,
                )
                .await
                .unwrap_or_else(|e| panic!("{tag}: timeline groups: {e}"));
            browser.close_page(&page).await;
        }
    }

    // The list pane: no nested scroller inside it.
    let page = browser
        .open_page(&format!("{base}#/runs"), 1280, 900, false)
        .await
        .expect("open");
    // A merged run is hidden by the default "Active" segment.
    browser
        .wait_for(
            &page,
            "!!document.querySelector('.state-chip[data-key=all]')",
            w,
        )
        .await
        .expect("segmented control");
    browser
        .eval(
            &page,
            "document.querySelector('.state-chip[data-key=all]').click(); true",
        )
        .await
        .unwrap();
    browser
        .wait_for(
            &page,
            "!!document.querySelector('#view-runs a.card.run-card')",
            w,
        )
        .await
        .expect("rows");
    let nested = browser
        .eval(
            &page,
            "(() => [...document.querySelectorAll('#view-runs *')].filter((e) => { \
             const o = getComputedStyle(e).overflowY; \
             return (o === 'auto' || o === 'scroll') && e.scrollHeight > e.clientHeight + 1; \
             }).map((e) => e.className || e.tagName))()",
        )
        .await
        .unwrap();
    assert_eq!(
        nested,
        serde_json::json!([]),
        "nested scroller in the list pane"
    );
    browser.close_page(&page).await;
}

fn seed_candidate(
    label: char,
    agent: &str,
    failed: Option<&str>,
    repo: &std::path::Path,
) -> magi::run::Candidate {
    magi::run::Candidate {
        index: (label as usize) - ('A' as usize),
        label,
        agent: agent.to_owned(),
        branch: format!("magi/seed/{label}"),
        worktree: repo.to_path_buf(),
        summary: String::new(),
        stat: String::new(),
        files: 1,
        commits: 1,
        empty: false,
        failed: failed.map(str::to_owned),
        verified_noop: None,
        duration_ms: 0,
        folded: false,
    }
}

/// A run with one candidate shows the compact solo strip in the Verdict panel
/// and no diagram; a run with two candidates keeps the diagram even when one
/// of them failed (the rule is the candidate count, not the viable count).
#[tokio::test]
async fn verdict_panel_is_a_solo_strip_only_for_one_candidate() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI is set but no Chrome/Chromium was found (set MAGI_CHROME)"
        );
        eprintln!("SKIP web_render: no Chrome/Chromium found (set MAGI_CHROME to run it)");
        return;
    };

    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let talks = Talks::at(home.join("talks"));

    let seed = |id: &str, cands: Vec<magi::run::Candidate>| {
        let mut run = RunState::new(
            fx.repo.clone(),
            "main".to_owned(),
            "0000000".to_owned(),
            "verdict panel shape".to_owned(),
            fx.config.clone(),
        );
        run.id = id.to_owned();
        run.status = RunStatus::Merged;
        run.candidates = cands;
        run.save_under(&home).expect("seed run");
    };
    let solo_id = "20260901-000010-cc10";
    let pair_id = "20260901-000011-cc11";
    seed(solo_id, vec![seed_candidate('A', "alpha", None, &fx.repo)]);
    seed(
        pair_id,
        vec![
            seed_candidate('A', "alpha", None, &fx.repo),
            seed_candidate('B', "beta", Some("quota"), &fx.repo),
        ],
    );

    let base = serve(&home, queue, talks, home.join("runs"), &fx.repo).await;
    let mut browser = cdp::Browser::launch(&chrome)
        .await
        .unwrap_or_else(|e| panic!("could not start Chrome at {}: {e}", chrome.display()));
    let w = Duration::from_secs(30);

    for (width, height, mobile) in [(1280u32, 900u32, false), (390, 844, true)] {
        let tag = format!("verdict solo @{width}px");
        let page = browser
            .open_page(&format!("{base}#/runs/{solo_id}"), width, height, mobile)
            .await
            .unwrap_or_else(|e| panic!("{tag}: open: {e}"));
        browser
            .wait_for(
                &page,
                "!!document.querySelector('#verdict-solo .advise-brief')",
                w,
            )
            .await
            .unwrap_or_else(|e| panic!("{tag}: solo strip never rendered: {e}"));
        let got = browser
            .eval(
                &page,
                "(() => { const s = document.getElementById('verdict-solo'); \
                 return { svgs: document.querySelectorAll('#converge svg').length, \
                 shown: !s.hidden, \
                 pill: s.querySelector('.advise-brief').textContent, \
                 chip: s.querySelector('.advise-chip').textContent, \
                 agent: getComputedStyle(s.querySelector('.advise-agent')).display, \
                 height: s.getBoundingClientRect().height, \
                 facts: document.getElementById('tally-facts').hidden }; })()",
            )
            .await
            .unwrap();
        assert_eq!(got["svgs"], 0, "{tag}: diagram drawn for a solo run");
        assert_eq!(got["shown"], true, "{tag}: strip hidden");
        assert_eq!(got["pill"], "solo", "{tag}: pill");
        let chip = got["chip"].as_str().unwrap_or_default();
        assert!(
            chip.contains('A') && chip.contains("alpha"),
            "{tag}: chip {chip}"
        );
        assert_ne!(got["agent"], "none", "{tag}: agent name hidden");
        assert!(
            got["height"].as_f64().unwrap_or(999.0) < 120.0,
            "{tag}: strip tall"
        );
        assert_eq!(got["facts"], true, "{tag}: facts shown");
        browser.close_page(&page).await;

        let tag = format!("verdict pair @{width}px");
        let page = browser
            .open_page(&format!("{base}#/runs/{pair_id}"), width, height, mobile)
            .await
            .unwrap_or_else(|e| panic!("{tag}: open: {e}"));
        browser
            .wait_for(
                &page,
                "document.querySelectorAll('#converge svg').length > 0",
                w,
            )
            .await
            .unwrap_or_else(|e| panic!("{tag}: diagram never rendered: {e}"));
        let hidden = browser
            .eval(&page, "document.getElementById('verdict-solo').hidden")
            .await
            .unwrap();
        assert_eq!(hidden, true, "{tag}: solo strip shown");
        browser.close_page(&page).await;
    }
}

/// In the two-pane layout a Queue row is one big target: clicking a part of it
/// that is not a link or a button opens the task in the right pane. The click
/// is a real mouse event at the row's status chip, so an ancestor that wrongly
/// swallows it (the section's `<details>`) shows up here.
#[tokio::test]
async fn queue_row_click_previews_task_in_split_pane() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI is set but no Chrome/Chromium was found (set MAGI_CHROME)"
        );
        eprintln!("SKIP web_render: no Chrome/Chromium found (set MAGI_CHROME to run it)");
        return;
    };

    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let talks = Talks::at(home.join("talks"));

    let mut run = RunState::new(
        fx.repo.clone(),
        "main".to_owned(),
        "0000000".to_owned(),
        "A run".to_owned(),
        fx.config.clone(),
    );
    run.id = "20260901-000001-aa01".to_owned();
    run.status = RunStatus::Reviewing;
    run.save_under(&home).expect("seed run");
    let ids = seed_tasks(&queue, &fx.repo, &run.id);

    let base = serve_with_client_probe(
        &home,
        queue,
        talks,
        home.join("runs"),
        &fx.repo,
        ClientProbe::Queue,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome)
        .await
        .unwrap_or_else(|e| panic!("could not start Chrome at {}: {e}", chrome.display()));
    let w = Duration::from_secs(30);
    let mut failures: Vec<String> = Vec::new();

    for width in [1280u32, 1950] {
        let tag = format!("queue click @{width}px");
        let page = browser
            .open_page(&format!("{base}#/queue"), width, 900, false)
            .await
            .expect("open");
        browser
            .wait_for(
                &page,
                "!!document.querySelector('#queue-state-chips [data-key=all]')",
                w,
            )
            .await
            .expect("queue toolbar");
        browser
            .eval(
                &page,
                "document.querySelector('#queue-state-chips [data-key=all]').click()",
            )
            .await
            .expect("show done rows too");
        let all = ids
            .iter()
            .map(|id| format!("!!document.querySelector('a[href=\"#/queue/{id}\"]')"))
            .collect::<Vec<_>>()
            .join(" && ");
        browser.wait_for(&page, &all, w).await.expect("rows");
        browser
            .eval(&page, "window.queueReady")
            .await
            .expect("live client boot completed");
        let chips = browser
            .eval(
                &page,
                r#"(() => {
                  const failures = [];
                  for (const name of ['RUN_STATUS', 'TASK_STATUS', 'QUESTION_STATUS', 'TALK_STATUS']) {
                    const slot = document.createElement('span');
                    let original;
                    for (const [status, meta] of Object.entries(deck[name])) {
                      deck.setChip(slot, status, deck[name]);
                      original ||= slot.firstChild;
                      const node = slot.firstChild;
                      if (node !== original || node.textContent !== status
                        || node.dataset.status !== status || node.dataset.glyph !== meta.glyph
                        || node.getAttribute('data-flight') !== (meta.flight ? '1' : null)) failures.push(`${name}: ${status}`);
                    }
                  }
                  return failures;
                })()"#,
            )
            .await
            .expect("chip transitions");
        assert_eq!(
            chips,
            serde_json::json!([]),
            "{tag}: stale chip attributes: {chips}"
        );
        browser
            .eval(
                &page,
                "window.queueInput = []; for (const kind of ['mousedown', 'mouseup', 'click']) \
                 document.addEventListener(kind, e => queueInput.push({ kind, \
                 id: e.target.closest('[data-task-id]')?.dataset.taskId, \
                 target: e.target.className, x: e.clientX, y: e.clientY }), true);",
            )
            .await
            .expect("capture queue input");
        browser
            .eval(
                &page,
                "document.querySelectorAll('details.list-section').forEach((d) => { d.open = true; })",
            )
            .await
            .expect("expand");
        browser
            .wait_for(&page, "!!document.querySelector('main[data-split]')", w)
            .await
            .unwrap_or_else(|e| panic!("{tag}: not in the two-pane layout: {e}"));
        browser.settle(Duration::from_millis(300)).await.unwrap();

        // The divider sits on the list/preview seam, is a labelled separator,
        // and resizes by keyboard; a double click restores the default.
        let divider = browser
            .eval(
                &page,
                "(() => { const d = document.getElementById('split-divider'); \
                 const m = document.getElementById('view-queue'); \
                 const r = d.getBoundingClientRect(); const w0 = m.getBoundingClientRect().width; \
                 const key = (k) => d.dispatchEvent(new KeyboardEvent('keydown', { key: k, bubbles: true, cancelable: true })); \
                 key('ArrowRight'); const w1 = m.getBoundingClientRect().width; \
                 d.dispatchEvent(new MouseEvent('dblclick', { bubbles: true })); \
                 const w2 = m.getBoundingClientRect().width; \
                 return { visible: r.width > 0 && r.height > 0, role: d.getAttribute('role'), \
                   orient: d.getAttribute('aria-orientation'), tab: d.tabIndex, \
                   gap: Math.abs(r.left - m.getBoundingClientRect().right), w0, w1, w2 }; })()",
            )
            .await
            .unwrap_or_else(|e| panic!("{tag}: divider: {e}"));
        let num = |k: &str| divider[k].as_f64().unwrap_or(f64::NAN);
        if divider["visible"] != true
            || divider["role"] != "separator"
            || divider["orient"] != "vertical"
            || num("tab") != 0.0
            || num("gap") > 2.0
            || (num("w1") - num("w0") - 16.0).abs() > 1.0
            || (num("w2") - num("w0")).abs() > 1.0
        {
            failures.push(format!("{tag}: split divider misbehaves: {divider}"));
        }

        for id in &ids {
            // Bring the row into view, then aim at its status chip: part of
            // the row, but not a link, a button or the title.
            let point = browser
                .eval(
                    &page,
                    &format!(
                        "(async () => {{ const row = document.querySelector('li.card[data-task-id=\"{id}\"]'); \
                         if (!row) return null; row.scrollIntoView({{ block: 'center', behavior: 'instant' }}); \
                         let previous = null; \
                         for (let n = 0; n < 120; n++) {{ \
                           await new Promise(resolve => requestAnimationFrame(resolve)); \
                           const c = row.querySelector('.card-top .chip'); \
                           if (!c) return null; const r = c.getBoundingClientRect(); \
                           const x = r.left + r.width / 2, y = r.top + r.height / 2; \
                           const t = document.elementFromPoint(x, y); \
                           const point = {{ x, y, inRow: !!t && c.contains(t), \
                             hit: t?.closest('[data-task-id]')?.dataset.taskId, \
                             scroll: document.getElementById('view-queue').scrollTop }}; \
                           if (previous && previous.x === x && previous.y === y \
                             && previous.scroll === point.scroll && point.inRow && point.hit === '{id}') {{ \
                             window.queueInput = []; window.pressedChip = c; return {{ ...point, stable: true }}; \
                           }} previous = point; \
                         }} return {{ ...previous, stable: false }}; }})()"
                    ),
                )
                .await
                .unwrap_or_else(|e| panic!("{tag}: locate {id}: {e}"));
            if point.is_null() || point["inRow"] != true || point["stable"] != true {
                failures.push(format!(
                    "{tag}: {id}: no clickable chip inside the row: {point}"
                ));
                continue;
            }
            for kind in ["mousePressed", "mouseReleased"] {
                browser
                    .call(
                        Some(&page.session),
                        "Input.dispatchMouseEvent",
                        serde_json::json!({
                            "type": kind, "x": point["x"], "y": point["y"],
                            "button": "left", "clickCount": 1,
                        }),
                    )
                    .await
                    .expect("mouse");
                if kind == "mousePressed" {
                    // Exercise the ordinary refresh while the button is held,
                    // rather than hoping a stream update hits this short gap.
                    let refresh = browser
                        .eval(
                            &page,
                            "(async () => { await deck.loadQueue(); \
                             const r = pressedChip.getBoundingClientRect(); \
                             return { connected: pressedChip.isConnected, \
                               x: r.left + r.width / 2, y: r.top + r.height / 2, \
                               input: queueInput }; })()",
                        )
                        .await
                        .expect("refresh during press");
                    assert_eq!(
                        refresh["connected"], true,
                        "{tag}: {id}: pressed chip replaced: {refresh}"
                    );
                    assert_eq!(
                        refresh["x"], point["x"],
                        "{tag}: {id}: chip moved: {refresh}"
                    );
                    assert_eq!(
                        refresh["y"], point["y"],
                        "{tag}: {id}: chip moved: {refresh}"
                    );
                }
            }
            let input = browser
                .eval(&page, "queueInput")
                .await
                .expect("input trace");
            for kind in ["mousedown", "mouseup", "click"] {
                assert!(
                    input
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|e| e["kind"] == kind && e["id"] == *id),
                    "{tag}: {id}: missing {kind} on the clicked row: {input}"
                );
            }
            let want = format!("#/tasks/{id}");
            // Identity, not the heading, proves this detail belongs to the
            // clicked row (titles need not be unique in a real queue).
            let shown = format!(
                "location.hash === {want:?} \
                 && !document.getElementById('view-task').hidden \
                 && document.getElementById('split-empty').hidden \
                 && !document.getElementById('task-h').textContent.includes('Loading task') \
                 && !document.getElementById('task-h').textContent.includes('could not be loaded') \
                 && document.getElementById('task-h').textContent.trim() !== '' \
                 && document.getElementById('view-task').dataset.taskId === {id:?}"
            );
            if browser
                .wait_for(&page, &shown, Duration::from_secs(5))
                .await
                .is_err()
            {
                let seen = browser
                    .eval(
                        &page,
                        "({ hash: location.hash, task: document.getElementById('view-task').hidden, \
                           id: document.getElementById('view-task').dataset.taskId, input: queueInput, \
                           empty: document.getElementById('split-empty').hidden, \
                           h: document.getElementById('task-h').textContent })",
                    )
                    .await
                    .unwrap_or_default();
                failures.push(format!(
                    "{tag}: {id}: clicking the row did not open it: {seen}"
                ));
                continue;
            }
        }
        browser.close_page(&page).await;
    }
    assert!(
        failures.is_empty(),
        "queue row clicks:\n  {}",
        failures.join("\n  ")
    );
}

/// The Settings link is a `.rail-link` from 720px up; a phone reaches it
/// through a gear in the header. It must be a real tap target that opens the
/// view, not crowd the brand or theme toggle, and never appear beside the rail link.
#[tokio::test]
async fn settings_gear_is_reachable_on_a_phone_and_never_doubles_the_rail_link() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI is set but no Chrome/Chromium was found (set MAGI_CHROME)"
        );
        eprintln!("SKIP web_render: no Chrome/Chromium found (set MAGI_CHROME to run it)");
        return;
    };

    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let talks = Talks::at(home.join("talks"));
    let base = serve(&home, queue, talks, home.join("runs"), &fx.repo).await;
    let mut browser = cdp::Browser::launch(&chrome)
        .await
        .unwrap_or_else(|e| panic!("could not start Chrome at {}: {e}", chrome.display()));
    let w = Duration::from_secs(30);

    // Phone: the gear is visible, big enough, clear of its neighbours.
    let page = browser
        .open_page(&format!("{base}#/runs"), 390, 844, true)
        .await
        .expect("open");
    browser
        .wait_for(&page, "!!document.getElementById('settings-btn')", w)
        .await
        .expect("gear in the DOM");
    browser
        .wait_for(
            &page,
            "document.getElementById('runs-count').textContent !== 'Loading…'",
            w,
        )
        .await
        .expect("client ready");
    // Glow assertions require motion regardless of the runner's OS settings.
    // The real press below separately exercises reduced motion, then restores
    // the OS preference after both modes have been checked.
    browser
        .call(
            Some(&page.session),
            "Emulation.setEmulatedMedia",
            serde_json::json!({"features": [{"name": "prefers-reduced-motion", "value": "no-preference"}]}),
        )
        .await
        .expect("enable motion for glow assertions");
    let feedback = browser.eval(&page, r##"(() => {
      const fails = [];
      const host = document.createElement('div');
      host.style.cssText = 'position:fixed;left:20px;top:200px;z-index:999';
      host.innerHTML = '<button class="btn">Dynamic <span>button</span></button><fieldset disabled><button>Disabled</button></fieldset><div inert><button>Inert</button></div><div aria-disabled="true"><button>Unavailable</button></div><div data-press><input></div><button disabled>Disabled</button>';
      document.body.append(host);
      const button = host.firstElementChild;
      const down = (node) => {
        const r = node.getBoundingClientRect();
        node.dispatchEvent(new PointerEvent('pointerdown', {bubbles:true, isPrimary:true, button:0, clientX:r.x+r.width/2, clientY:r.y+r.height/2}));
      };
      const clear = () => document.dispatchEvent(new PointerEvent('pointercancel'));
      down(button.firstElementChild);
      if (!button.hasAttribute('data-pressed')) fails.push('dynamic nested target did not press');
      if (document.querySelectorAll('.press-glow').length !== 1) fails.push('missing glow');
      if (getComputedStyle(document.querySelector('#press-feedback')).pointerEvents !== 'none') fails.push('overlay intercepts input');
      down(button);
      if (document.querySelectorAll('.press-glow').length !== 1) fails.push('glows accumulate');
      clear();
      if (button.hasAttribute('data-pressed') || document.querySelector('.press-glow')) fails.push('cancel did not clear');
      for (const node of host.querySelectorAll('fieldset button, [inert] button, [aria-disabled] button, input, button:disabled')) {
        down(node);
        if (host.querySelector('[data-pressed]') || document.querySelector('.press-glow')) fails.push('unavailable or input target reacted');
        clear();
      }
      down(button);
      document.dispatchEvent(new Event('scroll'));
      if (button.hasAttribute('data-pressed') || document.querySelector('.press-glow')) fails.push('scroll did not clear');
      button.focus();
      if (getComputedStyle(button).outlineStyle === 'none') fails.push('missing focus outline');
      host.setAttribute('data-press', '');
      host.setAttribute('data-pressed', '');
      button.setAttribute('data-pressed', '');
      if (getComputedStyle(host).opacity !== '1') fails.push('nested control also pressed its parent');
      if (getComputedStyle(button).opacity !== '0.78') fails.push('nested control lost feedback');
      host.remove();
      return fails;
    })()"##).await.expect("press feedback");
    assert_eq!(
        feedback,
        serde_json::json!([]),
        "press feedback regressions"
    );

    let pending = browser.eval(&page, r##"(async () => {
      const source = await (await fetch('/app.js')).text();
      let settle;
      const client = new Function('fetch', source.replace(/\nboot\(\);\s*$/, `
        return { request, press(target, age = 0) { pressedControl = target; pressedAt = performance.now() - age; } };
      `))(() => new Promise((resolve, reject) => { settle = { resolve, reject }; }));
      const button = document.createElement('button');
      document.body.append(button);
      const fails = [];
      for (const [method, age, expected] of [['GET', 0, false], ['POST', 601, false], ['POST', 0, true], ['PATCH', 0, true]]) {
        client.press(button, age);
        const promise = client.request('/test', { method });
        if ((button.getAttribute('aria-busy') === 'true') !== expected) fails.push(`${method}/${age}: pending state`);
        settle.resolve(new Response('{}'));
        await promise;
        if (button.hasAttribute('aria-busy')) fails.push(`${method}: pending not cleared`);
      }
      for (const outcome of ['http', 'network']) {
        button.setAttribute('aria-busy', 'false');
        client.press(button);
        const promise = client.request('/test', { method: 'POST' });
        if (outcome === 'network') settle.reject(new Error('offline'));
        else settle.resolve(new Response('{}', { status: 500 }));
        try { await promise; fails.push('failure swallowed'); } catch {}
        if (button.getAttribute('aria-busy') !== 'false') fails.push(`${outcome}: previous state lost`);
      }
      button.setAttribute('aria-busy', 'true');
      client.press(button);
      const promise = client.request('/test', { method: 'POST' });
      settle.resolve(new Response('{}'));
      await promise;
      if (button.getAttribute('aria-busy') !== 'true') fails.push('explicit pending scope cleared');
      button.remove();
      return fails;
    })()"##).await.expect("generic pending feedback");
    assert_eq!(
        pending,
        serde_json::json!([]),
        "pending feedback regressions"
    );

    let geometry = browser
        .eval(
            &page,
            r##"(() => {
              const fails = [];
              const shown = (e) => { const r = e.getBoundingClientRect(), cs = getComputedStyle(e);
                return r.width > 0 && r.height > 0 && cs.display !== "none" && cs.visibility !== "hidden"; };
              const hit = (a, b) => a.left < b.right - 1 && b.left < a.right - 1 && a.top < b.bottom - 1 && b.top < a.bottom - 1;
              const gear = document.getElementById("settings-btn");
              if (!shown(gear)) return ["gear is not visible at 390px"];
              const g = gear.getBoundingClientRect();
              if (g.width < 44 || g.height < 44) fails.push(`gear is ${g.width}x${g.height}, under 44px`);
              if (g.right > innerWidth + 1) fails.push("gear spills past the viewport");
              for (const sel of [".brand", "#theme-toggle"]) {
                const e = document.querySelector(sel);
                if (e && shown(e) && hit(g, e.getBoundingClientRect())) fails.push(`gear overlaps ${sel}`);
              }
              const visible = [...document.querySelectorAll('[data-nav="settings"]')].filter(shown).length;
              if (visible !== 1) fails.push(`${visible} visible Settings entries, want 1`);
              return fails;
            })()"##,
        )
        .await
        .expect("measure gear");
    assert_eq!(geometry, serde_json::json!([]), "phone header: {geometry}");

    // Motion-free feedback must survive an active decorative SVG descendant.
    browser
        .call(
            Some(&page.session),
            "Emulation.setEmulatedMedia",
            serde_json::json!({"features": [{"name": "prefers-reduced-motion", "value": "reduce"}]}),
        )
        .await
        .expect("reduce motion");
    // Tap it for real, at its centre.
    let point = browser
        .eval(
            &page,
            "(() => { const r = document.getElementById('settings-btn').getBoundingClientRect(); \
             return { x: r.left + r.width / 2, y: r.top + r.height / 2 }; })()",
        )
        .await
        .expect("locate gear");
    for kind in ["mousePressed", "mouseReleased"] {
        browser
            .call(
                Some(&page.session),
                "Input.dispatchMouseEvent",
                serde_json::json!({
                    "type": kind, "x": point["x"], "y": point["y"],
                    "button": "left", "clickCount": 1,
                }),
            )
            .await
            .expect("mouse");
        if kind == "mousePressed" {
            let pressed = browser
                .eval(
                    &page,
                    r##"(() => {
                      const gear = document.getElementById('settings-btn');
                      return {
                        childActive: !!gear.querySelector('svg:active'),
                        opacity: getComputedStyle(gear).opacity,
                        glow: !!document.querySelector('.press-glow'),
                      };
                    })()"##,
                )
                .await
                .expect("measure reduced-motion press");
            assert_eq!(
                pressed["childActive"], true,
                "SVG must be active: {pressed}"
            );
            assert_eq!(pressed["opacity"], "0.78", "link must react: {pressed}");
            assert_eq!(
                pressed["glow"], false,
                "motion must be suppressed: {pressed}"
            );
        }
    }
    browser
        .call(
            Some(&page.session),
            "Emulation.setEmulatedMedia",
            serde_json::json!({"features": []}),
        )
        .await
        .expect("restore motion preference");
    browser
        .wait_for(
            &page,
            "location.hash === '#/settings' \
             && !document.getElementById('view-settings').hidden \
             && document.getElementById('settings-btn').getAttribute('aria-current') === 'page'",
            w,
        )
        .await
        .unwrap_or_else(|e| panic!("tapping the gear did not open Settings: {e}"));
    let after = browser
        .eval(
            &page,
            r##"(() => {
              window.scrollTo(0, 0);
              const h = document.getElementById("settings-h");
              if (!h) return "no settings heading";
              const r = h.getBoundingClientRect();
              const top = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
              if (!top || !h.contains(top)) return "heading covered by " + (top ? (top.id || top.className || top.tagName) : "nothing");
              const others = [...document.querySelectorAll("[data-nav][aria-current]")]
                .filter((e) => e.dataset.nav !== "settings").map((e) => e.dataset.nav);
              return others.length ? "also current: " + others.join(",") : "ok";
            })()"##,
        )
        .await
        .expect("after");
    assert_eq!(after, "ok", "after tapping the gear");

    // Leaving Settings drops the highlight.
    browser
        .eval(&page, "location.hash = '#/runs'")
        .await
        .expect("navigate away");
    browser
        .wait_for(
            &page,
            "!document.getElementById('settings-btn').hasAttribute('aria-current')",
            w,
        )
        .await
        .expect("gear no longer current");
    browser.close_page(&page).await;

    // Desktop: the rail owns Settings and the gear stays out of the way.
    let page = browser
        .open_page(&format!("{base}#/runs"), 1280, 900, false)
        .await
        .expect("open desktop");
    browser
        .wait_for(&page, "!!document.getElementById('settings-btn')", w)
        .await
        .expect("gear in the DOM");
    let visible = browser
        .eval(
            &page,
            r##"[...document.querySelectorAll('[data-nav="settings"]')]
                 .filter((e) => { const r = e.getBoundingClientRect();
                   return r.width > 0 && r.height > 0 && getComputedStyle(e).display !== "none"; })
                 .map((e) => e.id || e.className)"##,
        )
        .await
        .expect("count");
    assert_eq!(
        visible,
        serde_json::json!(["rail-link"]),
        "desktop Settings entries"
    );
    browser.close_page(&page).await;
}

/// Exercise the actual client functions without boot's timers. The test-only
/// harness is appended to the embedded source; shipped assets need no hooks.
async fn client_harness(browser: &mut cdp::Browser, page: &cdp::Page) {
    // `open_page` returns right after `Page.navigate`; app.js looks up
    // elements at top level, so it must not run before the document is parsed.
    browser
        .wait_for(
            page,
            "document.readyState !== 'loading' && !!document.getElementById('decisions-list')",
            Duration::from_secs(30),
        )
        .await
        .expect("document parsed before the client harness");
    browser
        .eval(
            page,
            r#"(async () => {
      const source = await (await fetch('/app.js')).text();
      // Tag the final queue URL, after page paths and cursors are constructed.
      window.deck = new Function(source.replace('fetch(url, init)', 'fetch(url.startsWith("/api/queue") ? url + (url.includes("?") ? "&" : "?") + "test_client=1" : url, init)').replace(/\nboot\(\);\s*$/, `
        return { setChip, RUN_STATUS, TASK_STATUS, QUESTION_STATUS, TALK_STATUS, settingsState, renderSettings, loadSettings, saveSettings, linkify, refreshReferences, state, loadHealth, loadLoop, loadTalk, tickTalkWaits, loadStats, resumeConnection, onPageShow, unreachable, loadQueue, loadRuns, loadTalks, applyRevisions_, storeReads, statsAgentTone, statsBarPlan, statsBarRows, statsScatterPlan, renderStatsReviewerScatter, reviewPassed, voteTag, reviewStamp };
      `))();
      await Promise.all([deck.loadQueue(), deck.loadRuns(), deck.loadTalks()]);
    })()"#,
        )
        .await
        .expect("install client harness");
}

common::e2e! {
async fn machine_settings_context_and_overrides_fit_phone_and_desktop() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP settings context: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    // Publish only the roster: graph counts must stay at their default source
    // until this scene injects the repository overrides it checks below.
    publish_fixture_config(
        &fx,
        toml::to_string(&std::collections::BTreeMap::from([("agents", &fx.config.agents)]))
            .expect("serialize settings roster"),
    ).await;
    let home = fx.tmp.path().join("magi-home");
    let base = serve_with_client_probe(
        &home,
        Queue::at(home.join("queue")),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
        ClientProbe::Settings,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    for width in [390, 1280] {
        let page = browser
            .open_page(&format!("{base}#/settings"), width, 900, width == 390)
            .await
            .expect("page");
        // Inspect the live client's state, so there is only one settings
        // renderer and one request sequence throughout these interactions.
        let loaded = browser
            .wait_for(
                &page,
                "!!document.querySelector('#settings-body .set-role') && document.getElementById('settings-repo')?.disabled === false",
                Duration::from_secs(30),
            )
            .await;
        if let Err(error) = loaded {
            settings_failure(&mut browser, &page, &base, width, "initial load").await;
            panic!("live client settings loaded before checking geometry and states: {error}");
        }
        let result = browser.eval(&page, r#"(async () => {
          const s = deck.settingsState;
          const data = structuredClone(s.data);
          if (data.error || !data.roles.length) return ['fixture config did not load'];
          if (data.machine.path !== null || data.machine.exists) return ['fixture read machine configuration'];
          if (JSON.stringify(data.agents.map(a => a.id).sort()) !== JSON.stringify(['alpha', 'beta', 'gamma'])) return ['fixture roster did not load'];
          data.repositories = [
            {name: 'owner/same-name', path: '/checkouts/one/' + 'long-repository-name-'.repeat(8)},
            {name: 'owner/same-name', path: '/checkouts/two/same-name'}
          ];
          data.repo = data.repositories[0].path;
          const role = data.roles.find(r => r.count);
          role.source = 'repo'; role.editable = false; role.machine_value = ['machine-agent'];
          role.count.source = 'repo'; role.count.editable = false; role.count.machine_value = 1;
          s.data = data; s.repo = data.repo; s.repositories = data.repositories;
          deck.renderSettings();
          const fails = [];
          const picker = document.getElementById('settings-repo');
          const r = picker.getBoundingClientRect();
          if (r.width <= 0 || r.right > innerWidth + 1) fails.push('selector spills or is hidden');
          if (document.documentElement.scrollWidth > innerWidth + 1) fails.push('horizontal overflow');
          if (document.getElementById('settings-h').textContent !== 'Settings') fails.push('heading');
          if (!document.getElementById('settings-sub').textContent.startsWith('As seen from')) fails.push('context');
          if (picker.options.length !== 2 || !picker.options[0].textContent.includes(data.repo)) fails.push('checkout paths');
          const overrides = [...document.querySelectorAll('.set-override')];
          if (overrides.length !== 2 || overrides.some(e => !e.textContent.includes('Repository override') || !e.textContent.includes('shadowed'))) fails.push('override badges');
          if (!overrides[0].textContent.includes('machine-agent') || !overrides[1].textContent.includes('Machine value: 1')) fails.push('shadowed values');
          if (document.getElementById('set-count-' + role.key).disabled !== true) fails.push('override count editable');
          s.loading = true; deck.renderSettings();
          if (!document.getElementById('settings-repo').disabled) fails.push('loading selector enabled');
          s.loading = false; s.busy = true; deck.renderSettings();
          if (!document.getElementById('settings-repo').disabled) fails.push('saving selector enabled');
          s.busy = false; s.data = {...data, error: {message: 'broken selected config'}}; deck.renderSettings();
          if (document.getElementById('settings-repo').disabled || document.getElementById('settings-repo').options.length !== 2) fails.push('cannot recover from config error');
          s.data = null; s.message = {bad: true, text: 'request failed'}; deck.renderSettings();
          if (document.getElementById('settings-repo').disabled || document.getElementById('settings-repo').options.length !== 2) fails.push('cannot recover from request error');
          s.data = data; s.repo = data.repo; s.draft = {judges: ['a']}; deck.renderSettings();
          const confirm = window.confirm, fetch = window.fetch;
          const requests = [];
          try {
            window.confirm = () => false;
            let picker = document.getElementById('settings-repo');
            picker.value = data.repositories[1].path;
            picker.dispatchEvent(new Event('change'));
            if (s.repo !== data.repo || !s.draft.judges || picker.value !== data.repo) fails.push('discard cancellation lost edits');
            window.confirm = () => true;
            window.fetch = async (url, init) => {
              if (!String(url).startsWith('/api/settings')) return fetch(url, init);
              requests.push(String(url));
              return new Response(JSON.stringify({...data, repo: data.repositories[1].path}), {status: 200});
            };
            picker.value = data.repositories[1].path;
            picker.dispatchEvent(new Event('change'));
            while (s.loading) await new Promise(resolve => setTimeout(resolve, 10));
            if (Object.keys(s.draft).length || s.data.repo !== data.repositories[1].path) fails.push('context switch retained edits');
            if (!requests[0]?.includes('repo=' + encodeURIComponent(data.repositories[1].path))) fails.push('GET omitted selected context');
            s.draft = {judges: ['a']};
            await deck.saveSettings();
            if (!requests[1]?.includes('/api/settings/roles?repo=' + encodeURIComponent(data.repositories[1].path))) fails.push('PUT omitted selected context');
            const pending = [];
            window.fetch = (url, init) => String(url).startsWith('/api/settings')
              ? new Promise(resolve => pending.push(resolve)) : fetch(url, init);
            const first = deck.loadSettings(), second = deck.loadSettings();
            pending[1](new Response(JSON.stringify({...data, repo: 'newest'}), {status: 200}));
            await second;
            pending[0](new Response(JSON.stringify({...data, repo: 'stale'}), {status: 200}));
            await first;
            if (s.data.repo !== 'newest') fails.push('stale response replaced selection');
          } finally { window.confirm = confirm; window.fetch = fetch; }
          return fails;
        })()"#).await;
        if !result
            .as_ref()
            .is_ok_and(|value| *value == serde_json::json!([]))
        {
            settings_failure(&mut browser, &page, &base, width, "geometry and states").await;
        }
        let result = result.expect("settings geometry and states");
        assert_eq!(
            result,
            serde_json::json!([]),
            "settings at {width}px: {result}"
        );
        browser.close_page(&page).await;
    }
}
}

async fn settings_failure(
    browser: &mut cdp::Browser,
    page: &cdp::Page,
    base: &str,
    width: u32,
    stage: &str,
) {
    let state = browser
        .eval(
            page,
            r#"({
      settingsState: window.deck?.settingsState,
      body: document.getElementById('settings-body')?.innerText,
      error: document.getElementById('settings-error-text')?.innerText
    })"#,
        )
        .await;
    eprintln!("settings failure at {width}px ({stage}): {state:?}");
    eprintln!(
        "settings browser events: {:?}",
        browser.take_events(&page.session)
    );
    if let Some(requests) = diag::Requests::for_url(base) {
        eprintln!("settings HTTP trace: {}", requests.snapshot());
    }
}

#[tokio::test]
async fn delta_client_merges_rows_coalesces_and_recovers() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP delta client: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let ids = seed_tasks(&queue, &fx.repo, "run");
    let base = serve(
        &home,
        queue.clone(),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    let page = browser
        .open_page(&format!("{base}#/queue"), 1280, 900, false)
        .await
        .expect("page");
    browser
        .wait_for(
            &page,
            "!!document.querySelector('#queue-sections li.card')",
            Duration::from_secs(30),
        )
        .await
        .expect("loaded queue");
    client_harness(&mut browser, &page).await;
    let id = &ids[0];
    let unchanged = &ids[1];
    browser
        .eval(
            &page,
            &format!(
                r#"window.sameRow = deck.state.queue.find(t => t.id === {unchanged:?});
      deck.state.rev.queue = 1; performance.clearResourceTimings();"#
            ),
        )
        .await
        .unwrap();
    let mut task = queue.get(id).expect("task");
    task.title = "Updated through a delta".into();
    queue.put(&mut task).unwrap();
    let check = browser.eval(&page, &format!(r#"(async () => {{
      await deck.loadQueue({{rev: 2, delta: {{base: 1, changed: [{id:?}], removed: []}}}});
      return {{same: sameRow === deck.state.queue.find(t => t.id === {unchanged:?}),
        title: deck.state.queue.find(t => t.id === {id:?}).title,
        partial: performance.getEntriesByType('resource').some(r => r.name.includes('/api/queue?ids=') && r.name.includes('test_client=1'))}};
    }})()"#)).await.unwrap();
    assert_eq!(check["same"], true);
    assert_eq!(check["partial"], true);
    assert_eq!(check["title"], "Updated through a delta");

    let result = browser.eval(&page, r#"(async () => {
      const native = window.fetch;
      const requests = [];
      let release;
      window.fetch = async (url, options) => {
        if (String(url).startsWith('/api/queue') && String(url).includes('test_client=1')) {
          requests.push(String(url));
          if (requests.length === 1) await new Promise(resolve => release = resolve);
        }
        return native(url, options);
      };
      const first = deck.loadQueue({rev: 3, delta: {base: 2, changed: [], removed: []}});
      for (let rev = 4; rev <= 20; rev++) deck.loadQueue({rev, delta: {base: rev - 1, changed: [], removed: []}});
      const before = requests.length;
      release();
      await first;
      window.fetch = native;
      const coalesced = {before, count: requests.length, chained: requests[1] === '/api/queue?ids=&test_client=1', rev: deck.state.rev.queue};
      window.fetch = async () => { throw new Error('test read failed'); };
      await deck.loadQueue({rev: 21, delta: {base: 20, changed: [], removed: []}});
      const failedRev = deck.state.rev.queue;
      window.fetch = native;
      performance.clearResourceTimings();
      await deck.loadQueue({rev: 22, delta: {base: 21, changed: [], removed: []}});
      return {coalesced, failedRev, recovered: deck.state.rev.queue === 22,
        whole: performance.getEntriesByType('resource').some(r => r.name.endsWith('/api/queue/page?test_client=1'))};
    })()"#).await.unwrap();
    assert_eq!(
        result["coalesced"],
        serde_json::json!({"before": 1, "count": 2, "chained": true, "rev": 20})
    );
    assert!(result["failedRev"].is_null());
    assert_eq!(result["recovered"], true);
    assert_eq!(result["whole"], true);
    std::fs::remove_file(queue.path_of(id)).unwrap();
    let removed = browser
        .eval(
            &page,
            &format!(
                r#"(async () => {{
      await deck.loadQueue({{rev: 23, delta: {{base: 22, changed: [], removed: [{id:?}]}}}});
      return !deck.state.queue.some(t => t.id === {id:?});
    }})()"#
            ),
        )
        .await
        .unwrap();
    assert_eq!(removed, true);
    browser
        .eval(
            &page,
            r#"(async () => {
      const native = window.fetch;
      window.fetch = async () => { throw new Error('final event read failed'); };
      await deck.loadQueue({rev: 24});
      window.fetch = native;
      performance.clearResourceTimings();
    })()"#,
        )
        .await
        .unwrap();
    browser
        .wait_for(
            &page,
            "deck.state.rev.queue === 24",
            Duration::from_secs(10),
        )
        .await
        .expect("failed final event retries without another notification");
    let retry = browser.eval(&page, "performance.getEntriesByType('resource').some(r => r.name.endsWith('/api/queue/page?test_client=1'))").await.unwrap();
    assert_eq!(retry, true);
    browser.close_page(&page).await;
}

#[tokio::test]
async fn unreachable_banner_waits_out_transient_failures() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP unreachable grace: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    // No boot timers or stream: their successful reads could clear the same
    // banner while this test is driving failures with a controlled clock.
    let base = serve_with_client_probe(
        &home,
        queue,
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
        ClientProbe::Connection,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    let page = browser
        .open_page(&format!("{base}#/queue"), 1280, 900, false)
        .await
        .expect("page");
    browser
        .wait_for(
            &page,
            "!!window.deck && !!document.getElementById('alert')",
            Duration::from_secs(30),
        )
        .await
        .expect("page loaded");
    let r = browser
        .eval(
            &page,
            r#"(async () => {
      const native = window.fetch, nativeNow = Date.now;
      const onLine = Object.getOwnPropertyDescriptor(Navigator.prototype, 'onLine');
      const shown = () => !document.getElementById('alert').hidden;
      const out = {};
      let clock = nativeNow.call(Date);
      Date.now = () => clock;
      try {
        window.fetch = async () => { throw new TypeError('Failed to fetch'); };
        await deck.loadHealth();
        out.first = shown();
        clock += 5000; await deck.loadHealth();
        out.early = shown();
        clock += 20000; await deck.loadHealth();
        out.persisted = shown();
        Object.defineProperty(Navigator.prototype, 'onLine', { get: () => false, configurable: true });
        await deck.loadHealth();
        out.offlineHides = !shown();
        Object.defineProperty(Navigator.prototype, 'onLine', onLine);
        resetStore: {
          const gen = deck.unreachable;
          gen.since = null; gen.failures = 0;
        }
        await deck.loadQueue();
        out.storeQuiet = !shown();
        await deck.loadLoop({ background: true });
        out.loopQuiet = !shown();
        const detail = deck.state.talkDetail;
        const waits = deck.state.talkWaits;
        try {
          window.fetch = native;
          await deck.loadLoop({ background: true });
          deck.state.talkDetail = { id: 'waiting-chat', talk: null };
          deck.state.talkWaits = new Map(['waiting-chat', 'other-conversation'].map(id =>
            [id, { lastPoll: clock - 10000, waitFrom: clock, generation: 1 }]));
          const polls = [];
          window.fetch = async url => { polls.push(String(url)); throw new TypeError('Failed to fetch'); };
          /* tickTalkWaits does not await its requests. Drain the promise chain
             before inspecting the banner or replacing the fetch stub. */
          const tick = async () => {
            deck.tickTalkWaits();
            await new Promise(resolve => setTimeout(resolve, 0));
          };
          await tick();
          out.talkFirstQuiet = !shown();
          out.talkPolls = polls.length;
          out.talkCoreOnly = polls.every(url => url.endsWith('/core') || url.endsWith('/live'));
          out.talkLivePolls = polls.filter(url => url.endsWith('/live')).length;
          out.talkFailures = deck.unreachable.failures;
          await deck.loadHealth();
          clock += 10000;
          await deck.loadHealth();
          await tick();
          out.talkEarlyQuiet = !shown();
          out.parallelFailures = deck.unreachable.failures;
          clock += 10000;
          await tick();
          out.talkPersisted = shown();
          out.talkBannerKind = document.getElementById('alert').getAttribute('data-kind');
          window.fetch = native;
          await deck.loadLoop({ background: true });
          out.loopRecovered = !shown();
          out.loopFailures = deck.unreachable.failures;
          out.loopSince = deck.unreachable.since;
          window.fetch = async () => { throw new TypeError('Failed to fetch'); };
          clock += 10000;
          await tick();
          out.talkFreshGrace = !shown() && deck.unreachable.since === clock;
          await deck.loadTalk('waiting-chat');
          out.talkExplicit = shown();
          const actionError = document.getElementById('alert').textContent;
          window.fetch = native;
          await deck.loadLoop({ background: true });
          out.loopPreservesActionError = shown()
            && document.getElementById('alert').textContent === actionError;
          await deck.loadHealth();
          /* Keep body reads in the promise chain drained by tick. A native
             Response body stream can finish after its setTimeout callback.
             Match the text and header interfaces used by the transport. */
          window.fetch = async () => ({ ok: false, status: 500, headers: new Headers(),
            text: async () => JSON.stringify({ error: 'server failed' }) });
          clock += 10000;
          await tick();
          out.talkHttpImmediate = shown()
            && document.getElementById('alert').textContent.includes('server failed');
          window.fetch = async () => ({ ok: false, status: 404, headers: new Headers(),
            text: async () => '{}' });
          clock += 10000;
          await tick();
          out.talkGone = deck.state.talkDetail.gone === true
            && deck.state.talkWaits.size === 0 && !shown();
        } finally {
          deck.state.talkDetail = detail;
          deck.state.talkWaits = waits;
        }
        window.fetch = async () => { throw new TypeError('Failed to fetch'); };
        await deck.loadStats();
        out.statsExplicit = shown();
        window.fetch = native;
        await deck.loadHealth();
        out.cleared = !shown();
        window.fetch = async () => { throw new TypeError('Failed to fetch'); };
        deck.resumeConnection();
        clock += 1000; await deck.loadHealth();
        clock += 10000; await deck.loadHealth();
        window.fetch = native;
        await deck.loadStats();
        window.fetch = async () => { throw new TypeError('Failed to fetch'); };
        clock += 10000; await deck.loadHealth();
        out.successResets = !shown();
        deck.resumeConnection();
        window.fetch = async () => { throw new TypeError('Failed to fetch'); };
        Object.defineProperty(Navigator.prototype, 'onLine', { get: () => false, configurable: true });
        clock += 60000; await deck.loadHealth(); await deck.loadHealth();
        out.offline = shown();
        Object.defineProperty(Navigator.prototype, 'onLine', onLine);
        /* The pre-resume request fails only after the resume's own request has
           failed and the clock has moved past the grace period, so counting it
           would raise the banner; the generation guard must drop it. */
        let failLate;
        window.fetch = (url) => String(url).includes('/api/health')
          ? (window.fetch = async () => { throw new TypeError('Failed to fetch'); },
             new Promise((_, reject) => { failLate = () => reject(new TypeError('Failed to fetch')); }))
          : native(url);
        const stale = deck.loadHealth();
        deck.resumeConnection();
        await new Promise(r => setTimeout(r, 50));
        out.resumeFailures = deck.unreachable.failures;
        clock += 20000;
        failLate();
        await stale;
        await new Promise(r => setTimeout(r, 50));
        out.staleFailures = deck.unreachable.failures;
        out.stale = shown();
        await deck.loadHealth({ explicit: true });
        out.explicit = shown();
        const u = deck.unreachable, pageshow = (persisted) => {
          const before = u.gen;
          deck.onPageShow({ persisted });
          return u.gen - before;
        };
        window.fetch = async () => { throw new TypeError('Failed to fetch'); };
        await deck.loadHealth();
        out.pageshowAfterFailure = pageshow(false);
        u.since = null; u.failures = 0;
        out.pageshowHealthy = pageshow(false);
        out.pageshowPersisted = pageshow(true);
      } finally {
        window.fetch = native; Date.now = nativeNow;
        Object.defineProperty(Navigator.prototype, 'onLine', onLine);
      }
      return out;
    })()"#,
        )
        .await
        .unwrap();
    assert_eq!(r["first"], false);
    assert_eq!(r["early"], false);
    assert_eq!(r["persisted"], true);
    assert_eq!(r["offlineHides"], true);
    assert_eq!(r["storeQuiet"], true);
    assert_eq!(r["loopQuiet"], true);
    assert_eq!(r["talkFirstQuiet"], true);
    // Both waits poll core, and the shown one its live reply; failed reads
    // must not start sections, and a failed live poll counts as nothing.
    assert_eq!(r["talkPolls"], 3);
    assert_eq!(r["talkLivePolls"], 1);
    assert_eq!(r["talkCoreOnly"], true);
    assert_eq!(r["talkFailures"], 0);
    assert_eq!(r["talkEarlyQuiet"], true);
    assert_eq!(r["parallelFailures"], 2);
    assert_eq!(r["talkPersisted"], true);
    assert_eq!(r["talkBannerKind"], "unreachable");
    assert_eq!(r["loopRecovered"], true);
    assert_eq!(r["loopFailures"], 0);
    assert!(r["loopSince"].is_null());
    assert_eq!(r["talkFreshGrace"], true);
    assert_eq!(r["talkExplicit"], true);
    assert_eq!(r["loopPreservesActionError"], true);
    assert_eq!(r["talkHttpImmediate"], true);
    assert_eq!(r["talkGone"], true);
    assert_eq!(r["statsExplicit"], true);
    assert_eq!(r["successResets"], true);
    assert_eq!(r["cleared"], true);
    assert_eq!(r["offline"], false);
    assert_eq!(r["resumeFailures"], 0, "wake joins the held health request");
    assert_eq!(r["staleFailures"], 1);
    assert_eq!(r["stale"], false);
    assert_eq!(r["explicit"], true);
    assert_eq!(r["pageshowAfterFailure"], 1);
    assert_eq!(r["pageshowHealthy"], 0);
    assert_eq!(r["pageshowPersisted"], 1);
    browser.close_page(&page).await;
}

/// Run explicitly against a read-only snapshot of the operator's home. Only
/// JSON records are copied; neither the browser nor server touches that home.
#[tokio::test]
#[ignore = "manual before/after measurement; requires MAGI_WEB_BENCH_HOME"]
async fn delta_list_benchmark() {
    let source = std::path::PathBuf::from(
        std::env::var_os("MAGI_WEB_BENCH_HOME").expect("benchmark source"),
    );
    let chrome = cdp::find_chrome().expect("benchmark requires Chrome");
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    for store in ["queue", "talks", "questions", "runs"] {
        let target = home.join(store);
        std::fs::create_dir_all(&target).unwrap();
        for entry in std::fs::read_dir(source.join(store)).unwrap().flatten() {
            let (from, to) = if store == "runs" {
                let target = target.join(entry.file_name());
                std::fs::create_dir_all(&target).unwrap();
                (entry.path().join("run.json"), target.join("run.json"))
            } else {
                (entry.path(), target.join(entry.file_name()))
            };
            if from.extension().is_some_and(|ext| ext == "json") && from.is_file() {
                std::fs::copy(from, to).unwrap();
            }
        }
    }
    let base = serve(
        &home,
        Queue::at(home.join("queue")),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    let page = browser
        .open_page(&format!("{base}#/queue"), 1280, 900, false)
        .await
        .expect("page");
    browser
        .wait_for(
            &page,
            "!!document.querySelector('#queue-sections li.card')",
            Duration::from_secs(30),
        )
        .await
        .expect("queue loaded");
    client_harness(&mut browser, &page).await;
    for kind in ["runs", "queue+runs", "talks"] {
        let script = r#"(async () => {
      const source = await (await fetch('/app.js')).text();
      window.bench = new Function(source.replace(/\nboot\(\);\s*$/, `
        let renderMs = 0;
        for (const [name, render] of [['queue', renderQueue], ['runs', renderRuns], ['talks', renderTalks]]) {
          const timed = () => { const start = performance.now(); render(); renderMs += performance.now() - start; };
          if (name === 'queue') renderQueue = timed;
          if (name === 'runs') renderRuns = timed;
          if (name === 'talks') renderTalks = timed;
        }
        return { state, loadQueue, loadRuns, loadTalks, reset: () => renderMs = 0, time: () => renderMs };
      `))();
      await Promise.all([bench.loadQueue(), bench.loadRuns(), bench.loadTalks()]);
      const ids = Object.fromEntries(['queue', 'runs', 'talks'].map(k => [k,
        (k === 'queue' ? bench.state.queue.find(t => t.status_str === 'running') || bench.state.queue[0] : bench.state[k][0]).id]));
      const report = {};
      for (const kind of ['runs', 'queue+runs', 'talks']) {
        location.hash = kind === 'talks' ? '#/chat' : kind === 'runs' ? '#/runs' : '#/queue';
        await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
        report[kind] = {};
        for (const partial of [false, true]) {
          const samples = [];
          for (let n = 0; n < 25; n++) {
            bench.reset(); performance.clearResourceTimings();
            const change = name => ({rev: n + 1, delta: partial ? {base: bench.state.rev[name], changed: [ids[name]], removed: []} : null});
            if (kind === 'runs') await bench.loadRuns(change('runs'));
            if (kind === 'talks') await bench.loadTalks(change('talks'));
            if (kind === 'queue+runs') await Promise.all([bench.loadQueue(change('queue')), bench.loadRuns({rev: n + 1})]);
            // Resource timings are delivered after the response is consumed.
            await new Promise(resolve => setTimeout(resolve, 0));
            const bytes = performance.getEntriesByType('resource').filter(r => /\/api\/(queue|runs|talks)(\?|$)/.test(r.name)).reduce((sum, r) => sum + r.transferSize, 0);
            samples.push({bytes, renderMs: bench.time()});
          }
          const percentile = (key, p) => samples.map(s => s[key]).sort((a,b) => a-b)[Math.ceil(samples.length*p)-1];
          report[kind][partial ? 'after' : 'before'] = {bytesMedian: percentile('bytes', .5), bytesP95: percentile('bytes', .95), renderMedian: percentile('renderMs', .5), renderP95: percentile('renderMs', .95)};
        }
      }
      report.counts = Object.fromEntries(['queue','runs','talks'].map(k => [k, bench.state[k].length]));
      return report;
    })()"#.replace("['runs', 'queue+runs', 'talks']", &format!("['{kind}']"));
        let results = browser
            .eval(&page, &script)
            .await
            .expect("benchmark scenario");
        eprintln!("DELTA_BENCH {results}");
    }
    browser.close_page(&page).await;
}

#[tokio::test]
async fn stats_bars_are_stable_per_agent_and_honest_about_sample_size() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP stats bars: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let base = serve(
        &home,
        queue.clone(),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    let page = browser
        .open_page(&format!("{base}#/stats"), 390, 800, true)
        .await
        .expect("page");
    client_harness(&mut browser, &page).await;
    let out = browser
        .eval(
            &page,
            r#"(() => {
      const r = (agent, num, den) => ({ agent, fraction: `${num}/${den} won`,
        rate: den ? { pct: 100 * num / den, denominator: den } : null });
      const root = document.createElement('div');
      document.body.append(root);
      deck.statsBarRows(root, [r('a', 0, 2), r('sonnet', 56, 719), r('b', 1, 3), r('z', 0, 0), r('c', 9, 10)]);
      const rows = [...root.querySelectorAll('.bar-row')];
      const other = document.createElement('div');
      deck.statsBarRows(other, [r('sonnet', 1, 1), r('x', 5, 9)]);
      const tone = el => el.querySelector('.bar-fill').style.background;
      const sonnet = rows.find(x => x.textContent.includes('sonnet'));
      return {
        order: rows.map(x => x.querySelector('.bar-row-name').firstChild.textContent),
        low: rows.map(x => x.hasAttribute('data-low-n')),
        tags: rows.map(x => !!x.querySelector('.bar-row-tag')),
        tracks: rows.map(x => !!x.querySelector('.bar-track')),
        n719: sonnet.textContent.includes('n=719'),
        stable: tone(sonnet) === tone(other.querySelector('.bar-row')),
        spill: root.scrollWidth <= root.clientWidth + 1,
        n9: deck.statsBarPlan([r('q', 1, 9)])[0].tier,
        n10: deck.statsBarPlan([r('q', 1, 10)])[0].tier,
      };
    })()"#,
        )
        .await
        .unwrap();
    assert_eq!(
        out["order"],
        serde_json::json!(["c", "sonnet", "b", "a", "z"])
    );
    assert_eq!(
        out["low"],
        serde_json::json!([false, false, true, true, false])
    );
    assert_eq!(
        out["tags"],
        serde_json::json!([false, false, true, true, false])
    );
    assert_eq!(
        out["tracks"],
        serde_json::json!([true, true, true, true, false])
    );
    assert_eq!(out["n719"], true);
    assert_eq!(out["stable"], true);
    assert_eq!(out["spill"], true);
    assert_eq!(out["n9"], 1);
    assert_eq!(out["n10"], 0);
    browser.close_page(&page).await;
}

#[tokio::test]
async fn stats_scatter_plots_reviewers_on_a_log_axis() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP stats scatter: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let base = serve(
        &home,
        queue.clone(),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    let page = browser
        .open_page(&format!("{base}#/stats"), 390, 800, true)
        .await
        .expect("page");
    client_harness(&mut browser, &page).await;
    let out = browser
        .eval(
            &page,
            r#"(() => {
      const r = (agent, adopted, submitted) => ({ agent, adopted, submitted });
      const root = document.getElementById('stats-reviewers-scatter');
      const one = deck.statsScatterPlan([r('a', 1, 1)]);
      deck.renderStatsReviewerScatter([r('a', 1, 1)]);
      const hiddenOne = root.hidden;
      const rows = [r('tiny', 3, 3), r('big', 74, 160), r('mid', 20, 40)];
      const plan = deck.statsScatterPlan(rows);
      const by = Object.fromEntries(plan.dots.map(d => [d.agent, d]));
      deck.renderStatsReviewerScatter(rows);
      const ys = plan.dots.map(d => d.labelY).sort((x, y) => x - y);
      return {
        one: one === null, hiddenOne,
        shown: !root.hidden, dots: root.querySelectorAll('.scatter-dot').length,
        logX: (by.big.x - by.mid.x) < (by.mid.x - by.tiny.x) * 2,
        whisker: (by.tiny.yLo - by.tiny.yHi) > (by.big.yLo - by.big.yHi),
        hollow: [by.tiny.low, by.big.low],
        gaps: ys.every((y, i) => i === 0 || y - ys[i - 1] >= 10.99),
        spill: root.scrollWidth <= root.clientWidth + 1,
      };
    })()"#,
        )
        .await
        .unwrap();
    assert_eq!(out["one"], true);
    assert_eq!(out["hiddenOne"], true);
    assert_eq!(out["shown"], true);
    assert_eq!(out["dots"], 3);
    assert_eq!(out["logX"], true);
    assert_eq!(out["whisker"], true);
    assert_eq!(out["hollow"], serde_json::json!([true, false]));
    assert_eq!(out["gaps"], true);
    assert_eq!(out["spill"], true);
    browser.close_page(&page).await;
}

#[tokio::test]
async fn chat_persona_select_sits_beside_the_agent_select_without_overlap() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI is set but no Chrome/Chromium was found (set MAGI_CHROME)"
        );
        eprintln!("SKIP web_render: no Chrome/Chromium found (set MAGI_CHROME to run it)");
        return;
    };

    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let talks = Talks::at(home.join("talks"));
    let agent = fx.config.agents[0].id.clone();
    let mut t = talk::begin(&talks, &fx.config, fx.repo.clone(), Some(&agent)).expect("seed talk");
    talk::record(&mut t, &talks, "Which persona suits me?", Vec::new()).expect("seed turn");
    let talk_id = t.id.clone();

    let base = serve(&home, queue, talks, home.join("runs"), &fx.repo).await;
    let mut browser = cdp::Browser::launch(&chrome)
        .await
        .unwrap_or_else(|e| panic!("could not start Chrome at {}: {e}", chrome.display()));
    let w = Duration::from_secs(30);

    for (width, height, mobile) in [(1280u32, 900u32, false), (390, 844, true)] {
        let tag = format!("persona select @{width}px");
        let page = browser
            .open_page(&format!("{base}#/chat/{talk_id}"), width, height, mobile)
            .await
            .unwrap_or_else(|e| panic!("{tag}: open: {e}"));
        browser
            .wait_for(
                &page,
                "(() => { const b = document.getElementById('talk-persona-box'); \
                 return !!b && !b.hidden && document.querySelectorAll('#talk-persona option').length > 1; })()",
                w,
            )
            .await
            .unwrap_or_else(|e| panic!("{tag}: persona select never rendered: {e}"));
        let got = browser
            .eval(
                &page,
                "(() => { const s = document.getElementById('talk-persona'); \
                 const r = s.getBoundingClientRect(); \
                 const a = document.getElementById('talk-agent-box'); \
                 const ar = a.hidden ? null : a.getBoundingClientRect(); \
                 return { value: s.value, options: s.options.length, disabled: s.disabled, \
                 w: r.width, h: r.height, right: r.right, vw: document.documentElement.clientWidth, \
                 overlap: !!ar && ar.left < r.right - 1 && r.left < ar.right - 1 \
                   && ar.top < r.bottom - 1 && r.top < ar.bottom - 1 }; })()",
            )
            .await
            .unwrap_or_else(|e| panic!("{tag}: eval: {e}"));
        assert_eq!(got["value"], "default", "{tag}: {got}");
        assert!(got["options"].as_u64().unwrap_or(0) >= 8, "{tag}: {got}");
        assert_eq!(got["disabled"], false, "{tag}: {got}");
        assert!(
            got["w"].as_f64().unwrap_or(0.0) > 0.0 && got["h"].as_f64().unwrap_or(0.0) > 0.0,
            "{tag}: {got}"
        );
        assert!(
            got["right"].as_f64().unwrap_or(0.0) <= got["vw"].as_f64().unwrap_or(0.0) + 1.0,
            "{tag}: spills out {got}"
        );
        assert_eq!(
            got["overlap"], false,
            "{tag}: overlaps the agent select {got}"
        );
    }
}

// Persona and operator avatars load without overflowing either chat layout.
#[tokio::test]
async fn chat_avatars_load_and_do_not_overlap() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI is set but no Chrome/Chromium was found (set MAGI_CHROME)"
        );
        eprintln!("SKIP web_render: no Chrome/Chromium found (set MAGI_CHROME to run it)");
        return;
    };

    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let talks = Talks::at(home.join("talks"));
    let agent = fx.config.agents[0].id.clone();
    let mut t = talk::begin(&talks, &fx.config, fx.repo.clone(), Some(&agent)).expect("seed talk");
    talk::record(
        &mut t,
        &talks,
        &"A long operator message with wrapping text. ".repeat(12),
        Vec::new(),
    )
    .expect("seed turn");
    t.persona = "rei".to_owned();
    t.turns.push(talk::Turn {
        sender: None,
        who: talk::Who::Agent,
        body: "An answer.".to_owned(),
        at: t.turns[0].at,
        attachments: Vec::new(),
        usage: None,
        breaks: None,
        messages: Vec::new(),
        posted_by: None,
    });
    talks.put(&mut t).expect("seed agent turn");
    talk::queue_once(&mut t, &talks, "An automatic report.", "report").unwrap();
    talk::drain(&mut t, &talks).unwrap();
    let talk_id = t.id.clone();

    let base = serve(&home, queue, talks, home.join("runs"), &fx.repo).await;
    let mut browser = cdp::Browser::launch(&chrome)
        .await
        .unwrap_or_else(|e| panic!("could not start Chrome at {}: {e}", chrome.display()));
    let w = Duration::from_secs(30);

    for (width, height, mobile) in [(1280u32, 900u32, false), (390, 844, true)] {
        let tag = format!("chat avatars @{width}px");
        let page = browser
            .open_page(&format!("{base}#/chat/{talk_id}"), width, height, mobile)
            .await
            .unwrap_or_else(|e| panic!("{tag}: open: {e}"));
        browser
            .wait_for(
                &page,
                "(() => { const a = document.querySelector('#talk-persona-box img'); \
                 const b = document.querySelector('.turn[data-who=agent] .turn-avatar'); \
                 const c = document.querySelector('.turn[data-who=operator] .turn-avatar'); \
                 const d = document.querySelector('.turn[data-who=system] .turn-avatar'); \
                 return [a, b, c, d].every((img) => img && !img.hidden && img.complete && img.naturalWidth > 0); })()",
                w,
            )
            .await
            .unwrap_or_else(|e| panic!("{tag}: avatars never loaded: {e}"));
        // Exercise a configured long name without changing the fixture's config layers.
        browser
            .eval(
                &page,
                "document.querySelector('.turn[data-who=operator] .turn-who').textContent = 'OperatorWithAVeryLongDisplayName'.repeat(6); true",
            )
            .await
            .unwrap();
        for theme in ["light", "dark"] {
            browser
                .eval(
                    &page,
                    &format!("document.documentElement.dataset.theme = '{theme}'; true"),
                )
                .await
                .unwrap();
            let got = browser
                .eval(
                    &page,
                    "(() => { const hit = (a, b) => a.left < b.right - 1 && b.left < a.right - 1 \
                       && a.top < b.bottom - 1 && b.top < a.bottom - 1; \
                     const r = (e) => e.getBoundingClientRect(); \
                     const inside = (a, b) => a.left >= b.left - 1 && a.right <= b.right + 1; \
                     const box = document.getElementById('talk-persona-box'); \
                     const sel = document.getElementById('talk-persona'); \
                     const pa = box.querySelector('img'); \
                     const vw = document.documentElement.clientWidth; \
                     const turns = ['agent', 'operator', 'system'].map((kind) => { \
                       const turn = document.querySelector('.turn[data-who=' + kind + ']'); \
                       const img = turn.querySelector('.turn-avatar'); const who = turn.querySelector('.turn-who'); \
                       return { kind, src: img.getAttribute('src'), width: r(img).width, \
                         overlap: hit(r(img), r(who)), beside: r(who).left >= r(img).right - 1, inTurn: inside(r(img), r(turn)) && inside(r(who), r(turn)), \
                         inView: r(turn).left >= -1 && r(turn).right <= vw + 1, \
                         fits: turn.scrollWidth <= turn.clientWidth + 1 }; \
                     }); \
                     return { src: pa.getAttribute('src'), pw: r(pa).width, turns, \
                       selOverlap: hit(r(pa), r(sel)), inBox: inside(r(pa), r(box)), \
                       inView: r(pa).left >= -1 && r(pa).right <= vw + 1 }; })()",
                )
                .await
                .unwrap_or_else(|e| panic!("{tag} {theme}: eval: {e}"));
            assert!(
                got["src"].as_str().unwrap_or("").contains("persona=rei"),
                "{tag}: {got}"
            );
            assert!(got["pw"].as_f64().unwrap_or(0.0) <= 24.0, "{tag}: {got}");
            assert_eq!(got["selOverlap"], false, "{tag}: {got}");
            for k in ["inBox", "inView"] {
                assert_eq!(got[k], true, "{tag}: {k} {got}");
            }
            for turn in got["turns"].as_array().unwrap() {
                let src = turn["src"].as_str().unwrap();
                assert!(
                    if turn["kind"] == "operator" {
                        src.starts_with("/avatars/operator.svg?v=")
                    } else if turn["kind"] == "system" {
                        src.starts_with("/avatars/magi?v=")
                    } else {
                        src.contains("persona=rei")
                    },
                    "{tag}: {turn}"
                );
                let width = turn["width"].as_f64().unwrap();
                assert!(width > 0.0 && width <= 24.0, "{tag}: {turn}");
                assert_eq!(turn["overlap"], false, "{tag}: {turn}");
                for k in ["beside", "inTurn", "inView", "fits"] {
                    assert_eq!(turn[k], true, "{tag}: {k} {turn}");
                }
            }
        }
        browser.close_page(&page).await;
    }
}

// The Chat selectors are remembered per browser and applied to the next new
// conversation only; the conversation they were changed in keeps its values.
common::e2e! {
async fn chat_remembers_persona_and_implementers_for_new_conversations() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI is set but no Chrome/Chromium was found (set MAGI_CHROME)"
        );
        eprintln!("SKIP web_render: no Chrome/Chromium found (set MAGI_CHROME to run it)");
        return;
    };

    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    publish_fixture_roster(&fx).await;
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let talks = Talks::at(home.join("talks"));
    let agent = fx.config.agents[0].id.clone();
    let mut t = talk::begin(&talks, &fx.config, fx.repo.clone(), Some(&agent)).expect("seed talk");
    talk::record(&mut t, &talks, "Remember my choices", Vec::new()).expect("seed turn");
    let talk_id = t.id.clone();

    let base = serve(&home, queue, talks, home.join("runs"), &fx.repo).await;
    let mut browser = cdp::Browser::launch(&chrome)
        .await
        .unwrap_or_else(|e| panic!("could not start Chrome at {}: {e}", chrome.display()));
    let w = Duration::from_secs(30);
    let page = browser
        .open_page(&format!("{base}#/chat/{talk_id}"), 1280, 900, false)
        .await
        .unwrap_or_else(|e| panic!("open: {e}"));
    browser
        .wait_for(
            &page,
            "(() => { const s = document.getElementById('talk-persona'); \
             return !!s && !s.disabled && s.options.length > 1 \
               && !localStorage.getItem('magi-talk-defaults'); })()",
            w,
        )
        .await
        .unwrap_or_else(|e| {
            panic!("persona select never rendered (or something was stored on load): {e}")
        });

    browser
        .eval(
            &page,
            "(() => { const s = document.getElementById('talk-persona'); \
             s.value = 'rei'; s.dispatchEvent(new Event('change')); return true; })()",
        )
        .await
        .unwrap_or_else(|e| panic!("change persona: {e}"));
    browser
        .wait_for(
            &page,
            "(() => { try { return JSON.parse(localStorage.getItem('magi-talk-defaults')).persona === 'rei'; } \
             catch (_) { return false; } })()",
            w,
        )
        .await
        .unwrap_or_else(|e| panic!("persona was not remembered: {e}"));
    browser
        .wait_for(
            &page,
            "(() => { const s = document.getElementById('talk-implementers'); return !!s && !s.disabled; })()",
            w,
        )
        .await
        .unwrap_or_else(|e| panic!("implementers select never settled: {e}"));
    browser
        .eval(
            &page,
            "(() => { const s = document.getElementById('talk-implementers'); \
             s.value = '3'; s.dispatchEvent(new Event('change')); return true; })()",
        )
        .await
        .unwrap_or_else(|e| panic!("change implementers: {e}"));
    // The config may refuse 3 here; either way the stored value is whatever
    // the server confirmed for this conversation, never a guess.
    browser
        .wait_for(
            &page,
            "(() => { const s = document.getElementById('talk-implementers'); return !!s && !s.disabled; })()",
            w,
        )
        .await
        .unwrap_or_else(|e| panic!("implementers change never settled: {e}"));

    browser
        .eval(
            &page,
            "(() => { document.getElementById('talk-start-go').click(); return true; })()",
        )
        .await
        .unwrap_or_else(|e| panic!("start: {e}"));
    // Wait for the new record before inspecting its remembered count.
    browser
        .wait_for(
            &page,
            &format!(
                "(() => {{ const s = document.getElementById('talk-persona'); \
                 const n = document.getElementById('talk-implementers'); \
                 return location.hash.startsWith('#/chat/') && !location.hash.endsWith('{talk_id}') \
                   && !!s && !s.disabled && s.value === 'rei' \
                   && !!n && !n.disabled; }})()"
            ),
            w,
        )
        .await
        .unwrap_or_else(|e| panic!("new conversation did not start with the remembered persona: {e}"));

    let stored = browser
        .eval(
            &page,
            "(() => JSON.parse(localStorage.getItem('magi-talk-defaults')))()",
        )
        .await
        .unwrap_or_else(|e| panic!("read stored: {e}"));
    let implementers = stored["implementers"].as_u64();
    if let Some(n) = implementers {
        let got = browser
            .eval(
                &page,
                "(() => document.getElementById('talk-implementers').value)()",
            )
            .await
            .unwrap_or_else(|e| panic!("read implementers: {e}"));
        assert_eq!(
            got,
            n.to_string(),
            "new conversation takes the remembered count: {stored}"
        );
    }

    // The original conversation keeps its own stored values.
    let original = browser
        .eval(
            &page,
            &format!(
                "(async () => {{ const r = await fetch('/api/talks/{talk_id}'); \
                 const t = await r.json(); return {{ persona: t.persona, implementers: t.implementers }}; }})()"
            ),
        )
        .await
        .unwrap_or_else(|e| panic!("read original: {e}"));
    assert_eq!(original["persona"], "rei", "{original}");
}
}

// Regression guard, no browser needed: the fixture's own `[[agents]]` must
// load whatever the operator keeps in their machine layer. `isolated` hands
// the child an empty machine layer; without it this fails on any machine whose
// own `config.toml` declares `[[agents]]`.
common::e2e! {
async fn fixture_roster_loads_without_the_machine_layer() {
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    publish_fixture_roster(&fx).await;
}
}

/// The server discovers config from origin/main, rather than the in-memory
/// fixture used to seed talks. Give both sides the same mock roster.
async fn publish_fixture_roster(fx: &common::Fixture) {
    publish_fixture_config(
        fx,
        toml::to_string(&fx.config).expect("serialize fixture config"),
    )
    .await;
}

async fn publish_fixture_config(fx: &common::Fixture, text: String) {
    std::fs::write(fx.repo.join("magi.toml"), text).expect("write fixture config");
    for args in [
        vec!["add", "magi.toml"],
        vec!["commit", "-m", "configure test roster"],
        vec!["push", "origin", "main"],
    ] {
        magi::git::git(&fx.repo, &args)
            .await
            .expect("publish fixture config");
    }
    let (discovered, _) =
        magi::config::Config::discover(&fx.repo, None).expect("discover published fixture config");
    assert!(discovered.agents.iter().any(|spec| spec.id == "beta"));
}

// Successful selector changes must be remembered even when their response
// arrives after the operator has opened another conversation.
common::e2e! {
async fn chat_remembers_selector_changes_after_navigation() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI is set but no Chrome/Chromium was found (set MAGI_CHROME)"
        );
        eprintln!("SKIP web_render: no Chrome/Chromium found (set MAGI_CHROME to run it)");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    publish_fixture_roster(&fx).await;
    let home = fx.tmp.path().join("magi-home");
    let talks = Talks::at(home.join("talks"));
    let agent = fx.config.agents[0].id.clone();
    let first = talk::begin(&talks, &fx.config, fx.repo.clone(), Some(&agent)).unwrap();
    let second = talk::begin(&talks, &fx.config, fx.repo.clone(), Some(&agent)).unwrap();
    let base = serve(
        &home,
        Queue::at(home.join("queue")),
        talks,
        home.join("runs"),
        &fx.repo,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("launch Chrome");
    let page = browser
        .open_page(&format!("{base}#/chat/{}", first.id), 1280, 900, false)
        .await
        .expect("open chat");
    let w = Duration::from_secs(30);
    for (field, value) in [
        ("agent", fx.config.agents[1].id.as_str()),
        ("persona", "rei"),
        ("implementers", "3"),
    ] {
        browser
            .eval(&page, &format!(
                "location.hash = '#/chat/{}'; true",
                first.id
            ))
            .await
            .expect("return to first chat");
        let ready = browser
            .wait_for(
                &page,
                &format!(
                    "location.hash === '#/chat/{}' \
                     && document.getElementById('talk-meta')?.title.startsWith('{}\\n') \
                     && document.getElementById('talk-agent')?.options.length > 1 \
                     && document.getElementById('talk-persona')?.options.length > 1 \
                     && document.getElementById('talk-{field}')?.disabled === false",
                    first.id, first.id
                ),
                w,
            )
            .await;
        if let Err(error) = ready {
            let snapshot = browser.eval(&page, "({ hash: location.hash, body: document.body?.innerText, agent: document.getElementById('talk-agent')?.outerHTML })").await;
            panic!("selector ready: {error}; {snapshot:?}");
        }
        browser
            .eval(
                &page,
                &format!(
                    r#"(() => {{
                        const originalFetch = window.fetch;
                        window.releaseTalkPreference = null;
                        window.fetch = async (...args) => {{
                            const response = await originalFetch(...args);
                            if (String(args[0]).endsWith('/{}/{field}') && args[1]?.method === 'POST') {{
                                if (!response.ok) throw new Error(await response.text());
                                window.fetch = originalFetch;
                                await new Promise(resolve => {{ window.releaseTalkPreference = resolve; }});
                            }}
                            return response;
                        }};
                        const select = document.getElementById('talk-{field}');
                        select.value = '{value}';
                        select.dispatchEvent(new Event('change'));
                        return true;
                    }})()"#,
                    first.id
                ),
            )
            .await
            .expect("change selector with response held");
        browser
            .wait_for(
                &page,
                "typeof window.releaseTalkPreference === 'function'",
                w,
            )
            .await
            .expect("server accepted change");
        // A hash change and a matching agent can describe the loading shell:
        // cached summaries already contain that agent. Wait for the rendered
        // record's identity so the delayed response really lands on another
        // loaded conversation, regardless of fetch/hashchange timing.
        browser
            .eval(&page, &format!(
                "location.hash = '#/chat/{}'; true",
                second.id
            ))
            .await
            .expect("navigate away");
        browser
            .wait_for(
                &page,
                &format!(
                    "location.hash === '#/chat/{}' \
                     && document.getElementById('talk-meta')?.title.startsWith('{}\\n') \
                     && document.getElementById('talk-agent')?.value === '{}'",
                    second.id, second.id, agent
                ),
                w,
            )
            .await
            .expect("second chat loaded");
        browser
            .eval(&page, "window.releaseTalkPreference(); true")
            .await
            .expect("release successful response");
        browser
            .wait_for(
                &page,
                &format!(
                    "String(JSON.parse(localStorage.getItem('magi-talk-defaults') || '{{}}').{field}) === '{value}'"
                ),
                w,
            )
            .await
            .unwrap_or_else(|e| panic!("{field} was not remembered after navigation: {e}"));
        let current = browser
            .eval(&page, "({ agent: document.getElementById('talk-agent').value, persona: document.getElementById('talk-persona').value, implementers: Number(document.getElementById('talk-implementers').value) })")
            .await
            .expect("read second chat");
        assert_eq!(current["agent"], agent);
        assert_eq!(current["persona"], "default");
        assert_eq!(current["implementers"], 1);
    }
    // A new document cannot finish the old document's response handlers.
    // Confirmed defaults must survive independently in browser storage.
    browser.close_page(&page).await;
    let page = browser
        .open_page(&format!("{base}#/chat/{}", second.id), 1280, 900, false)
        .await
        .expect("reopen chat in a new document");
    browser.wait_for(&page, &format!(
        "document.getElementById('talk-meta')?.title.startsWith('{}\\n') \
         && document.getElementById('talk-implementers')?.disabled === false", second.id
    ), w).await.expect("reopened chat loaded");
    let stored = browser.eval(&page, "JSON.parse(localStorage.getItem('magi-talk-defaults'))")
        .await.expect("read defaults in new document");
    assert_eq!(stored["agent"], fx.config.agents[1].id);
    assert_eq!(stored["persona"], "rei");
    assert_eq!(stored["implementers"], 3);
}
}

// A slow destination must never show the previous conversation's count.
// Hold the core response so this checks the loading shell, not fetch timing.
common::e2e! {
async fn chat_clears_previous_implementers_while_loading() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "CI requires Chrome");
        eprintln!("SKIP web_render: no Chrome/Chromium found (set MAGI_CHROME to run it)");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    publish_fixture_roster(&fx).await;
    let home = fx.tmp.path().join("magi-home");
    let talks = Talks::at(home.join("talks"));
    let agent = &fx.config.agents[0].id;
    let mut first = talk::begin(&talks, &fx.config, fx.repo.clone(), Some(agent)).unwrap();
    talk::switch_implementers(&mut first, &talks, 3).unwrap();
    let mut second = talk::begin(&talks, &fx.config, fx.repo.clone(), Some(agent)).unwrap();
    talk::switch_implementers(&mut second, &talks, 2).unwrap();
    let base = serve(
        &home,
        Queue::at(home.join("queue")),
        talks,
        home.join("runs"),
        &fx.repo,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("launch Chrome");
    let page = browser
        .open_page(&format!("{base}#/chat/{}", first.id), 1280, 900, false)
        .await
        .expect("open first chat");
    let w = Duration::from_secs(30);
    browser
        .wait_for(
            &page,
            &format!(
                "document.getElementById('talk-meta')?.title.startsWith('{}\\n') \
                     && document.getElementById('talk-implementers')?.value === '3' \
                     && document.getElementById('talk-implementers')?.disabled === false \
                     && !!document.querySelector('#talks-list a[href=\"#/chat/{}\"]')",
                first.id, second.id
            ),
            w,
        )
        .await
        .expect("first chat and destination summary loaded");
    browser
        .eval(
            &page,
            &format!(
                r#"(() => {{
                        const originalFetch = window.fetch;
                        window.releaseTalkCore = null;
                        window.fetch = async (...args) => {{
                            const response = await originalFetch(...args);
                            if (String(args[0]).endsWith('/{}/core')) {{
                                if (!response.ok) throw new Error(await response.text());
                                window.fetch = originalFetch;
                                await new Promise(resolve => {{ window.releaseTalkCore = resolve; }});
                            }}
                            return response;
                        }};
                        location.hash = '#/chat/{}';
                        return true;
                    }})()"#,
                second.id, second.id
            ),
        )
        .await
        .expect("hold destination core");
    browser
        .wait_for(&page, "typeof window.releaseTalkCore === 'function'", w)
        .await
        .expect("destination core held");
    let shell = browser.eval(&page,
        "({ value: document.getElementById('talk-implementers').value, disabled: document.getElementById('talk-implementers').disabled })")
        .await.expect("read loading shell");
    // The list projection has no implementer count: show no selection until
    // core arrives, rather than borrowing a value from the previous chat.
    assert_eq!(shell["value"], "");
    assert_eq!(shell["disabled"], true);
    browser
        .eval(&page, "window.releaseTalkCore(); true")
        .await
        .expect("release core");
    browser
        .wait_for(
            &page,
            &format!(
                "document.getElementById('talk-meta')?.title.startsWith('{}\\n') \
                     && document.getElementById('talk-implementers')?.disabled === false",
                second.id
            ),
            w,
        )
        .await
        .expect("destination loaded");
    let loaded = browser
        .eval(&page, "document.getElementById('talk-implementers').value")
        .await
        .expect("read destination count");
    assert_eq!(loaded, "2");
    assert_eq!(
        browser
            .eval(&page, "localStorage.getItem('magi-talk-defaults')")
            .await
            .expect("read defaults"),
        Value::Null,
        "navigation must not write defaults"
    );
}
}

/// The per-conversation selectors are chips just above the composer, so a
/// long transcript never has to be scrolled to the top to change one.
#[tokio::test]
async fn chat_selector_chips_stay_reachable_with_a_long_transcript() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI is set but no Chrome/Chromium was found (set MAGI_CHROME)"
        );
        eprintln!("SKIP web_render: no Chrome/Chromium found (set MAGI_CHROME to run it)");
        return;
    };

    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let talks = Talks::at(home.join("talks"));
    let agent = fx.config.agents[0].id.clone();
    let mut t = talk::begin(&talks, &fx.config, fx.repo.clone(), Some(&agent)).expect("seed talk");
    for i in 0..40 {
        talk::record(&mut t, &talks, &format!("Question number {i}"), Vec::new())
            .expect("seed turn");
    }
    let talk_id = t.id.clone();

    let base = serve(&home, queue, talks, home.join("runs"), &fx.repo).await;
    let mut browser = cdp::Browser::launch(&chrome)
        .await
        .unwrap_or_else(|e| panic!("could not start Chrome at {}: {e}", chrome.display()));
    let w = Duration::from_secs(30);

    for (width, height, mobile) in [(1280u32, 900u32, false), (390, 844, true)] {
        let tag = format!("selector chips @{width}px");
        let page = browser
            .open_page(&format!("{base}#/chat/{talk_id}"), width, height, mobile)
            .await
            .unwrap_or_else(|e| panic!("{tag}: open: {e}"));
        browser
            .wait_for(
                &page,
                "(() => { const b = document.getElementById('talk-persona-box'); \
                 return !!b && !b.hidden && document.querySelectorAll('#talk-persona option').length > 1 \
                 && document.querySelectorAll('#talk-turns > li').length >= 40; })()",
                w,
            )
            .await
            .unwrap_or_else(|e| panic!("{tag}: never rendered: {e}"));
        let got = browser
            .eval(
                &page,
                "(() => { window.scrollTo(0, document.documentElement.scrollHeight); \
                 const vw = document.documentElement.clientWidth, vh = window.innerHeight; \
                 const hit = (r) => ({ x: r.left + r.width / 2, y: r.top + r.height / 2 }); \
                 const rect = (id) => document.getElementById(id).getBoundingClientRect(); \
                 const dock = document.querySelector('.dock'); \
                 const dr = dock && dock.offsetParent !== null ? dock.getBoundingClientRect() : null; \
                 const cross = (a, b) => !!b && a.left < b.right - 1 && b.left < a.right - 1 \
                   && a.top < b.bottom - 1 && b.top < a.bottom - 1; \
                 const tap = matchMedia('(min-width: 720px) and (pointer: fine)').matches ? 24 : 44; \
                 const out = { inHead: document.querySelectorAll('.view-head select').length, chips: [] }; \
                 for (const id of ['talk-agent-box', 'talk-persona-box', 'talk-implementers-box']) { \
                   const box = document.getElementById(id), r = box.getBoundingClientRect(); \
                   const p = hit(r), top = document.elementFromPoint(p.x, p.y); \
                   out.chips.push({ id, visible: !box.hidden && r.width > 0, tall: r.height >= tap, \
                     inside: r.top >= 0 && r.bottom <= vh && r.left >= 0 && r.right <= vw, \
                     hit: !!top && box.contains(top), \
                     clash: cross(r, rect('f-talk-say')) || cross(r, rect('talk-send')) || cross(r, dr) }); \
                 } \
                 out.scrolled = window.scrollY > 0 || document.getElementById('talk-turns').scrollTop > 0; \
                 return out; })()",
            )
            .await
            .unwrap_or_else(|e| panic!("{tag}: eval: {e}"));
        assert_eq!(got["inHead"], 0, "{tag}: selector left in the head {got}");
        for c in got["chips"].as_array().expect("chips") {
            // The agent chip is hidden while no agent is installed (a CI
            // runner has none); persona and implementers are always shown.
            if c["id"] == "talk-agent-box" && c["visible"] == false {
                continue;
            }
            assert_eq!(c["visible"], true, "{tag}: {c}");
            assert_eq!(c["tall"], true, "{tag}: too short {c}");
            assert_eq!(c["inside"], true, "{tag}: outside the viewport {c}");
            assert_eq!(c["hit"], true, "{tag}: covered by something else {c}");
            assert_eq!(c["clash"], false, "{tag}: overlaps composer or dock {c}");
        }
    }
}

/// The whole-review stamp is a pure condition over the run record, and the
/// vote tag stamps only a plain approve (承認) or a reject (否決).
#[tokio::test]
async fn review_stamp_condition_and_vote_tags() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI is set but no Chrome/Chromium was found (set MAGI_CHROME)"
        );
        eprintln!("SKIP web_render: no Chrome/Chromium found (set MAGI_CHROME to run it)");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let base = serve(
        &home,
        queue.clone(),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    let page = browser
        .open_page(&format!("{base}#/runs"), 390, 800, true)
        .await
        .expect("page");
    client_harness(&mut browser, &page).await;
    let out = browser
        .eval(
            &page,
            r#"(() => {
      const rec = (vote, extra) => Object.assign({ reviewer: 1, agent: 'a', vote, findings: [] }, extra || {});
      const round = (extra) => Object.assign({ round: 1, clean: true, blocking: 0, expected: 2,
        verdict: 'approve', reviews: [rec('approve'), rec('approve')], reconsideration: [] }, extra || {});
      const run = (r, extra) => Object.assign({ id: 'x', status: 'ready', reviews: [r] }, extra || {});
      const finding = { id: 'R1-1-1', severity: 'minor', title: 't' };
      const cases = {
        pass: run(round()),
        none: run(round(), { reviews: [] }),
        stalled: run(round(), { status: 'stalled' }),
        failed: run(round({ reviews: [rec('approve'), rec('approve', { failed: 'boom' })] })),
        absent: run(round({ reviews: [rec('approve')] })),
        withFindings: run(round({ verdict: 'approve_with_findings', reviews: [rec('approve'), rec('approve_with_findings')] })),
        reject: run(round({ verdict: 'reject' })),
        revote: run(round({ reconsideration: [{ reviewer: 1, vote: 'approve_with_findings' }] })),
        open: run(round({ clean: false, blocking: 1 })),
        minor: run(round({ reviews: [rec('approve', { findings: [finding] }), rec('approve')] })),
      };
      const passed = {};
      for (const [k, v] of Object.entries(cases)) passed[k] = deck.reviewPassed(v);
      const text = (v) => deck.voteTag(v, '').textContent;
      const stamp = deck.reviewStamp();
      document.body.append(stamp);
      const box = stamp.getBoundingClientRect();
      return {
        passed,
        approve: text('approve'), awf: text('approve_with_findings'), reject: text('reject'), failed: text('failed'),
        stampText: stamp.textContent,
        fits: box.right <= window.innerWidth + 1 && box.left >= -1 && document.documentElement.scrollWidth <= window.innerWidth + 1,
      };
    })()"#,
        )
        .await
        .unwrap();
    for (k, v) in out["passed"].as_object().unwrap() {
        assert_eq!(v, &serde_json::json!(k == "pass"), "reviewPassed {k}");
    }
    assert_eq!(out["approve"], "approve \u{627f}\u{8a8d}");
    assert_eq!(out["awf"], "approve w/ findings");
    assert_eq!(out["reject"], "reject \u{5426}\u{6c7a}");
    assert_eq!(out["failed"], "failed");
    assert_eq!(out["stampText"], "\u{627f}\u{8a8d}REVIEW PASSED");
    assert_eq!(out["fits"], true);
    browser.close_page(&page).await;
}

#[tokio::test]
async fn linkify_builds_anchors_and_keeps_markup_as_text() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP linkify: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let mut target = Task::new(
        "Reference target".into(),
        "Target".into(),
        fx.repo.clone(),
        Source::Human,
    );
    target.id = "20260908-205803-12ba".into();
    target.status = TaskStatus::Held;
    target.hold_reason = Some("dead の修正を待つ".into());
    let mut alphabetic = Task::new(
        "Alphabetic id".into(),
        "Target".into(),
        fx.repo.clone(),
        Source::Human,
    );
    alphabetic.id = "20260908-205804-dead".into();
    queue.put(&mut alphabetic).unwrap();
    target.last_error = Some("See task@12ba and question d678".into());
    queue.put(&mut target).unwrap();
    let talks = Talks::at(home.join("talks"));
    let mut chat = talk::begin(&talks, &fx.config, fx.repo.clone(), None).unwrap();
    talks.remove(&chat.id).unwrap();
    chat.id = "20260908-205806-6f0d".into();
    std::fs::write(
        home.join("talks").join(format!("{}.json", chat.id)),
        serde_json::to_vec(&chat).unwrap(),
    )
    .unwrap();
    talk::record(
        &mut chat,
        &talks,
        "Task 12ba and `12ba`. dead の修正を待つ。Unknown 0000.\n\n```\n12ba\n```",
        Vec::new(),
    )
    .unwrap();
    chat.turns[0].who = talk::Who::Agent;
    chat.turns[0].sender = None;
    chat.turns[0].messages.clear();
    talks.put(&mut chat).unwrap();
    // Match a long-lived conversation without copying operator history. Ordinary
    // prose must stay readable while store-backed reference decoration is slow.
    for i in 1..85 {
        talk::record(
            &mut chat,
            &talks,
            &format!(
                "Synthetic message {i}.\n\n{}",
                "Conversation details remain available before related records arrive. ".repeat(20)
            ),
            Vec::new(),
        )
        .unwrap();
    }
    for turn in chat.turns.iter_mut().skip(2).step_by(2) {
        turn.who = talk::Who::Agent;
        turn.sender = None;
        turn.messages.clear();
    }
    talks.put(&mut chat).unwrap();
    target.source = Source::Agent {
        run: chat.id.clone(),
        node: magi::queue::CHAT_NODE.into(),
    };
    queue.put(&mut target).unwrap();
    let questions = magi::ask::Questions::at(home.join("questions"));
    let mut question = magi::ask::Question::new(
        "run".into(),
        "merge".into(),
        "operator".into(),
        "Recorded approval".into(),
        "detail".into(),
        Vec::new(),
    );
    question.id = "20260908-205805-d678".into();
    question.status = magi::ask::QuestionStatus::Answered;
    questions.put(&mut question).unwrap();
    let base = serve(&home, queue.clone(), talks, home.join("runs"), &fx.repo).await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    let page = browser
        .open_page("about:blank", 1280, 900, false)
        .await
        .expect("page");
    browser
        .call(
            Some(&page.session),
            "Page.addScriptToEvaluateOnNewDocument",
            serde_json::json!({"source": r#"(() => {
                const original = window.fetch;
                let release;
                const gate = new Promise(resolve => { release = resolve; });
                window.delayedChatReads = { references: 0, sections: 0, health: 0 };
                let failSections = true;
                window.releaseChatReads = release;
                window.fetch = async (...args) => {
                    const url = String(args[0]);
                    const kind = url === '/api/references' ? 'references'
                        : url.endsWith('/sections') ? 'sections'
                        : url === '/api/health' ? 'health' : null;
                    if (kind) {
                        window.delayedChatReads[kind]++;
                        await gate;
                    }
                    if (kind === 'sections' && failSections) {
                        failSections = false;
                        return new Response(JSON.stringify({ error: 'Delayed sections unavailable' }), { status: 503 });
                    }
                    return original(...args);
                };
            })()"#}),
        )
        .await
        .unwrap();
    // A second tab can leave the transcript hidden on Windows. Reference
    // decoration intentionally waits for visibility; foreground this rendering
    // fixture explicitly rather than depending on Chrome's tab activation.
    let background = browser
        .call(
            None,
            "Target.createTarget",
            serde_json::json!({"url": "about:blank"}),
        )
        .await
        .unwrap();
    browser
        .call(
            None,
            "Target.activateTarget",
            serde_json::json!({"targetId": background["targetId"]}),
        )
        .await
        .unwrap();
    browser
        .call(
            Some(&page.session),
            "Page.navigate",
            serde_json::json!({"url": format!("{base}#/chat/{}", chat.id)}),
        )
        .await
        .unwrap();
    browser
        .call(
            Some(&page.session),
            "Page.bringToFront",
            serde_json::json!({}),
        )
        .await
        .unwrap();
    // Keep secondary responses held until a painted transcript is observable.
    // Save the result so the gate is released even if this assertion fails.
    let transcript = browser
        .wait_for(
            &page,
            "!document.hidden && document.querySelectorAll('#talk-turns > li').length === 85 \
             && document.getElementById('talk-turns').textContent.includes('Synthetic message 84.') \
             && document.querySelector('#talk-turns pre code')?.textContent.trim() === '12ba' \
             && window.delayedChatReads.references > 0 \
             && window.delayedChatReads.sections > 0 \
             && window.delayedChatReads.health > 0 \
             && document.getElementById('talk-core-state').hidden \
             && !document.getElementById('talk-sections-state').hidden \
             && document.getElementById('talk-agent').disabled \
             && document.getElementById('talk-persona').disabled \
             && document.getElementById('talk-turns').getClientRects().length > 0",
            Duration::from_secs(30),
        )
        .await;
    browser
        .eval(&page, "window.savedTurn = document.querySelector('#talk-turns > li'); document.getElementById('f-talk-say').value = 'Unsent draft'; window.releaseChatReads(); true")
        .await
        .unwrap();
    transcript.expect(
        "transcript paints while sections and references remain held and bulk reads resume",
    );
    browser
        .wait_for(&page, "!!document.querySelector('#talk-sections-state button') && document.getElementById('talk-agent').disabled", Duration::from_secs(30))
        .await.expect("secondary failure offers a local retry");
    browser
        .eval(
            &page,
            "document.querySelector('#talk-sections-state button').click(); true",
        )
        .await
        .unwrap();
    browser
        .wait_for(
            &page,
            "document.querySelectorAll('.turn[data-who=agent] a[href=\"#/tasks/20260908-205803-12ba\"]').length === 2 \
             && window.delayedChatReads.sections >= 2 \
             && document.getElementById('talk-sections-state').hidden \
             && !document.getElementById('talk-tasks-panel').hidden \
             && document.querySelector('#talk-turns > li') === window.savedTurn \
             && document.getElementById('f-talk-say').value === 'Unsent draft' \
             && !document.getElementById('talk-persona').disabled \
             && document.getElementById('talk-persona').options.length > 1",
            Duration::from_secs(30),
        )
        .await
        .expect("retry populates related tasks and decorates the preserved transcript");
    browser
        .eval(&page, "location.hash = '#/queue'; true")
        .await
        .unwrap();
    browser
        .wait_for(
            &page,
            "!!document.querySelector('#queue-sections li.card')",
            Duration::from_secs(30),
        )
        .await
        .expect("loaded queue");
    client_harness(&mut browser, &page).await;
    let out = browser
        .eval(
            &page,
            r#"(() => {
      const text = 'Pr: https://github.com/o/r/pull/635 (https://github.com/yukimemi/magi/pull/636). `https://x.test/a`; javascript:alert(1) <b>x</b> ftp://h/';
      const div = document.createElement('div');
      deck.linkify(div, text);
      deck.linkify(div, text, { replace: true });
      deck.linkify(div, text, { replace: true });
      const anchors = [...div.querySelectorAll('a')];
      return {
        hrefs: anchors.map(a => a.getAttribute('href')),
        rel: anchors.map(a => a.rel),
        target: anchors.map(a => a.target),
        bold: div.querySelectorAll('b').length,
        text: div.textContent === text,
      };
    })()"#,
        )
        .await
        .unwrap();
    assert_eq!(
        out["hrefs"],
        serde_json::json!([
            "https://github.com/o/r/pull/635",
            "https://github.com/yukimemi/magi/pull/636",
            "https://x.test/a"
        ])
    );
    assert_eq!(
        out["rel"],
        serde_json::json!([
            "noopener noreferrer",
            "noopener noreferrer",
            "noopener noreferrer"
        ])
    );
    assert_eq!(
        out["target"],
        serde_json::json!(["_blank", "_blank", "_blank"])
    );
    assert_eq!(out["bold"], 0);
    assert_eq!(out["text"], true);
    browser
        .eval(
            &page,
            &format!(
                "window.referenceDocument = document; location.hash = '#/chat/{}'; true",
                chat.id
            ),
        )
        .await
        .unwrap();
    browser.wait_for(&page,
        "document.querySelectorAll('.turn[data-who=agent] a[href=\"#/tasks/20260908-205803-12ba\"]').length === 2",
        Duration::from_secs(30)).await.expect("Markdown text and code references");
    let out = browser.eval(&page, r##"(() => {
      const turn = document.querySelector('.turn[data-who=agent]');
      const links = [...turn.querySelectorAll('a')];
      const out = { alphabetic: !!turn.querySelector('a[href="#/tasks/20260908-205804-dead"]'), blockLinks: turn.querySelectorAll('pre a').length,
        sameTab: links.every(a => !a.target), unknown: links.some(a => a.textContent === '0000') };
      links[0].click();
      return out;
    })()"##).await.unwrap();
    assert_eq!(
        out,
        serde_json::json!({ "alphabetic": true, "blockLinks": 0, "sameTab": true, "unknown": false })
    );
    browser.wait_for(&page,
        "location.hash === '#/tasks/20260908-205803-12ba' && !!document.querySelector('#task-note a[href=\"#/tasks/20260908-205804-dead\"]') && !!document.querySelector('#task-error a')",
        Duration::from_secs(30)).await.expect("task note and error references");
    assert_eq!(
        browser
            .eval(&page, "window.referenceDocument === document")
            .await
            .unwrap(),
        true
    );
    // Only candidate-bearing ranges may be resent after their first resolution.
    assert_eq!(
        browser
            .eval(
                &page,
                r##"(async () => {
      const original = window.fetch;
      const plain = 'Reference probe ordinary prose';
      const candidate = 'Reference probe candidate 12ba';
      const counts = { plain: 0, candidate: 0 };
      window.fetch = (url, init) => {
        if (url === '/api/references') {
          for (const item of JSON.parse(init.body)) {
            if (item.text === plain) counts.plain++;
            if (item.text === candidate) counts.candidate++;
          }
        }
        return original(url, init);
      };
      const div = document.createElement('div'); document.body.append(div);
      try {
        deck.linkify(div, plain);
        deck.linkify(div, candidate);
        const settled = async () => {
          for (let i = 0; i < 300; i++) {
            if (div.querySelector('a')) return;
            await new Promise(resolve => setTimeout(resolve, 10));
          }
          throw new Error('reference probe did not resolve');
        };
        await settled();
        // A resolved anchor means the whole batch, including prose, was applied.
        deck.refreshReferences();
        for (let i = 0; i < 300 && counts.candidate < 2; i++) {
          await new Promise(resolve => setTimeout(resolve, 10));
        }
        return counts;
      } finally {
        window.fetch = original;
        div.remove();
      }
    })()"##
            )
            .await
            .unwrap(),
        serde_json::json!({ "plain": 1, "candidate": 2 })
    );
    // A delayed decorator must never overwrite a newer text value or navigate.
    browser.eval(&page, r##"(() => {
      const original = window.fetch;
      window.fetch = (url, init) => {
        if (url !== '/api/references') return original(url, init);
        window.fetch = original;
        return new Promise(resolve => { window.referenceRelease = () => resolve(original(url, init)); });
      };
      const div = document.createElement('div'); div.id = 'reference-race'; document.body.append(div);
      deck.linkify(div, '12ba');
      return true;
    })()"##).await.unwrap();
    browser
        .wait_for(
            &page,
            "typeof window.referenceRelease === 'function'",
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    assert_eq!(
        browser
            .eval(
                &page,
                r##"(async () => {
      const div = document.getElementById('reference-race');
      div.textContent = 'changed';
      window.referenceRelease();
      await new Promise(resolve => setTimeout(resolve, 200));
      return div.textContent === 'changed' && !div.querySelector('a')
        && location.hash === '#/tasks/20260908-205803-12ba';
    })()"##
            )
            .await
            .unwrap(),
        true
    );
    browser.eval(&page, r##"(() => {
      const source = document.querySelector('#task-meta a[href="#/chat/20260908-205806-6f0d"]');
      const approval = document.querySelector('#task-error a[href="#/questions/20260908-205805-d678"]');
      if (!source || !approval) throw new Error('missing source or approval reference');
      approval.click(); return true;
    })()"##).await.unwrap();
    browser.wait_for(&page,
        "location.hash === '#/questions/20260908-205805-d678' && document.activeElement.classList.contains('ask-summary') && document.activeElement.textContent === 'Recorded approval'",
        Duration::from_secs(30)).await.expect("answered question permalink focuses its card");
    browser.eval(&page, r##"(() => {
      const div = document.createElement('div'); div.id = 'reference-live'; document.body.append(div);
      deck.linkify(div, '9abc'); return true;
    })()"##).await.unwrap();
    let mut late = Task::new(
        "Late reference".into(),
        "Target".into(),
        fx.repo.clone(),
        Source::Human,
    );
    late.id = "20260908-205809-9abc".into();
    queue.put(&mut late).unwrap();
    browser
        .eval(&page, "deck.refreshReferences(); true")
        .await
        .unwrap();
    browser
        .wait_for(
            &page,
            "!!document.querySelector('#reference-live a')",
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    std::fs::remove_file(queue.path_of(&late.id)).unwrap();
    browser
        .eval(&page, "deck.refreshReferences(); true")
        .await
        .unwrap();
    browser.wait_for(&page,
        "!document.querySelector('#reference-live a') && document.getElementById('reference-live').textContent === '9abc' && location.hash === '#/questions/20260908-205805-d678'",
        Duration::from_secs(30)).await.expect("store changes invalidate references without navigating");
}

struct QuestionSeed<'a> {
    id: &'a str,
    run: &'a str,
    node: &'a str,
    seat: &'a str,
    summary: &'a str,
    asked_at: &'a str,
    choices: &'a [&'a str],
}

fn seed_questions(home: &std::path::Path, seeds: &[QuestionSeed<'_>]) {
    let store = magi::ask::Questions::at(home.join("questions"));
    for seed in seeds {
        let mut q = magi::ask::Question::new(
            seed.run.to_owned(),
            seed.node.to_owned(),
            seed.seat.to_owned(),
            seed.summary.to_owned(),
            String::new(),
            seed.choices.iter().map(|c| (*c).to_owned()).collect(),
        );
        q.id = seed.id.to_owned();
        q.asked_at = seed.asked_at.parse().expect("valid question timestamp");
        store.put(&mut q).expect("seed question");
    }
}

/// Persisted question IDs stay visible in each treatment and survive the same
/// keyed reconciliation used by SSE, without taking focus from an answer.
#[tokio::test]
async fn question_identity_disclosure_copy_and_live_updates() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "CI requires Chrome");
        eprintln!("SKIP question identity: no Chrome/Chromium found");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    seed_questions(
        &home,
        &[
            QuestionSeed {
                id: "20261012-230524-5d55",
                run: "20261012-230500-aaaa",
                node: magi::github_text::ASK_NODE,
                seat: magi::github_text::ASK_SEAT,
                summary: "Choose the posting text",
                asked_at: "2026-10-12T23:05:26Z",
                choices: &[
                    magi::github_text::USE_FALLBACK,
                    magi::github_text::POST_ORIGINAL,
                ],
            },
            QuestionSeed {
                id: "20261012-230525-bbbb",
                run: "20261012-230500-aaaa",
                node: "implement",
                seat: "impl-A",
                summary: "Choose the posting text",
                asked_at: "2026-10-12T23:05:25Z",
                choices: &[],
            },
            QuestionSeed {
                id: "20261012-230526-cccc",
                run: "20261012-230500-aaaa",
                node: magi::land::APPROVAL_NODE,
                seat: "land",
                summary: "Choose the posting text",
                asked_at: "2026-10-12T23:05:24Z",
                choices: &[magi::land::APPROVE, magi::land::HOLD],
            },
        ],
    );
    let base = serve_with_client_probe(
        &home,
        Queue::at(home.join("queue")),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
        ClientProbe::Questions,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.unwrap();
    for (width, height, mobile) in [(1280, 900, false), (390, 844, true)] {
        let page = browser
            .open_page(&format!("{base}#/questions"), width, height, mobile)
            .await
            .unwrap();
        browser
            .wait_for(
                &page,
                "!!window.deck && Array.isArray(deck.state.questions) && deck.state.questions.length === 3",
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        let ids = [
            "20261012-230524-5d55",
            "simple",
            "20261012-230525-abcd",
            "ending-",
            "",
        ];
        let shorts = browser
            .eval(
                &page,
                &format!("{}.map(deck.shortId)", serde_json::to_string(&ids).unwrap()),
            )
            .await
            .unwrap();
        let expected: Vec<_> = ids.iter().map(|id| magi::ask::short_id(id)).collect();
        assert_eq!(shorts, serde_json::json!(expected));
        let out = browser.eval(&page, r##"(async () => {
          const check = (ok, why) => { if (!ok) throw new Error(why); };
          await window.queueReady;
          while (deck.storeReads.get('questions')) await deck.storeReads.get('questions').promise;
          await deck.loadQuestionOrigins();
          await new Promise(r => requestAnimationFrame(r));
          const q = deck.state.questions.find(item => item.id === '20261012-230524-5d55');
          const normal = deck.state.questions.find(item => item.id === '20261012-230525-bbbb');
          const merge = deck.state.questions.find(item => item.id === '20261012-230526-cccc');
          check(Boolean(q && normal && merge), 'seeded questions missing');
          const rows = [...document.querySelectorAll('#questions-list .ask')];
          check(rows.length === 3, 'question cards missing');
          check(rows.map(r => r.querySelector('summary').textContent).join(',') === '#5d55,#bbbb,#cccc', 'wrong short IDs');
          const row = rows[0], identity = row.querySelector('.question-identity');
          identity.querySelector('summary').click();
          check(identity.open, 'tap did not expand');
          check(identity.querySelector('code').textContent === q.id, 'wrong full ID');
          check(getComputedStyle(identity.querySelector('code')).userSelect === 'text', 'manual copy unavailable');
          const tap = identity.querySelector('summary').getBoundingClientRect();
          check(tap.height >= (matchMedia('(min-width: 720px) and (pointer: fine)').matches ? 24 : 44), 'small tap target');
          deck.focusFirstAsk();
          await new Promise(r => requestAnimationFrame(r));
          check(document.activeElement === row.querySelector('.ask-summary'), 'initial question focus missing');
          // A queued route focus must not take focus back from a new answer.
          deck.focusFirstAsk();
          const draft = rows[1].refs.text; draft.value = 'Keep this draft'; draft.focus();
          deck.state.questions = deck.state.questions.map(q => ({ ...q })); deck.renderQuestions();
          check(row === document.querySelector('#questions-list .ask'), 'row replaced');
          check(row.querySelector('.question-identity') === identity && identity.open, 'disclosure reset');
          check(document.activeElement === draft && draft.value === 'Keep this draft', 'draft or focus lost');
          let copied;
          Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: async id => { copied = id; } } });
          const copy = identity.querySelector('button'); copy.click();
          await new Promise(r => requestAnimationFrame(r));
          check(copied === q.id && identity.querySelector('[role=status]').textContent === 'Copied full ID.', 'copy failed');
          const realExecCommand = document.execCommand;
          const textareas = document.querySelectorAll('textarea').length;
          draft.setSelectionRange(1, 4, 'backward');
          const beforeScroll = [scrollX, scrollY], beforeRect = identity.getBoundingClientRect();
          const beforeViewport = [visualViewport.width, visualViewport.height];
          let legacyCalls = 0;
          document.execCommand = command => {
            legacyCalls++;
            const field = document.activeElement;
            check(command === 'copy' && field.tagName === 'TEXTAREA' && field.value === q.id, 'wrong fallback content');
            check(field.readOnly && field.inputMode === 'none', 'fallback can open keyboard');
            check(field.selectionStart === 0 && field.selectionEnd === q.id.length, 'fallback selection incomplete');
            check(getComputedStyle(field).position === 'fixed' && getComputedStyle(field).opacity === '0', 'fallback visible');
            return true;
          };
          navigator.clipboard.writeText = async () => { throw new Error('denied'); };
          copy.click(); await new Promise(r => setTimeout(r, 0));
          check(legacyCalls === 1 && identity.querySelector('[role=status]').textContent === 'Copied full ID.', 'rejection fallback failed');
          Object.defineProperty(navigator, 'clipboard', { configurable: true, value: undefined });
          copy.click();
          check(legacyCalls === 2, 'missing API fallback was deferred');
          await new Promise(r => setTimeout(r, 0));
          check(identity.querySelector('[role=status]').textContent === 'Copied full ID.', 'missing API fallback failed');
          check(document.activeElement === draft, 'fallback lost draft focus');
          check(draft.selectionStart === 1 && draft.selectionEnd === 4 && draft.selectionDirection === 'backward', 'fallback lost draft selection');
          check(document.querySelectorAll('textarea').length === textareas, 'fallback leaked textarea');
          check(scrollX === beforeScroll[0] && scrollY === beforeScroll[1], 'fallback scrolled');
          const afterRect = identity.getBoundingClientRect();
          check(afterRect.x === beforeRect.x && afterRect.y === beforeRect.y && afterRect.width === beforeRect.width && afterRect.height === beforeRect.height, 'fallback changed layout');
          check(visualViewport.width === beforeViewport[0] && visualViewport.height === beforeViewport[1], 'fallback changed viewport');
          for (const throws of [false, true]) {
            document.execCommand = () => { if (throws) throw new Error('blocked'); return false; };
            copy.click(); await new Promise(r => setTimeout(r, 0));
            check(identity.querySelector('[role=status]').textContent.includes('Select the full ID'), 'copy failure hidden');
            check(window.getSelection().toString() === q.id, 'failed copy did not select full ID');
            check(document.querySelectorAll('textarea').length === textareas, 'failed fallback leaked textarea');
          }
          document.execCommand = realExecCommand;
          const full = identity.querySelector('code').getBoundingClientRect();
          check(full.right <= innerWidth && full.left >= 0, 'full ID overflow');
          let request;
          const realFetch = window.fetch;
          window.fetch = async (url, options) => {
            if (url !== '/api/questions/' + q.id + '/answer') return realFetch(url, options);
            request = { url, body: JSON.parse(options.body) };
            return new Response(JSON.stringify({ ...q, status: 'answered', answer: request.body }), { status: 200, headers: { 'Content-Type': 'application/json' } });
          };
          row.refs.choices.querySelector('button').click();
          try {
            const deadline = performance.now() + 5000;
            while (row.dataset.state !== 'answered' && performance.now() < deadline) {
              await new Promise(r => setTimeout(r, 10));
            }
          } finally { window.fetch = realFetch; }
          check(request.url.endsWith('/' + q.id + '/answer'), 'answer used short or run ID');
          check(request.body.choice === 'use fallback' && row.dataset.state === 'answered', 'answer behavior changed');
          deck.renderAsks({ id: q.run });
          check(document.querySelectorAll('#run-asks .question-identity').length === 3, 'compact IDs missing');
          deck.openPanel(merge);
          const dialogId = document.querySelector('#panel-full-identity .question-identity');
          check(dialogId.querySelector('summary').textContent === '#cccc', 'approval panel ID missing');
          dialogId.querySelector('summary').click();
          check(dialogId.open && dialogId.querySelector('code').textContent === merge.id, 'panel full ID missing');
          check(dialogId.querySelector('code').getBoundingClientRect().right <= innerWidth, 'panel ID overflow');
          // Leave the modal open for the trusted fallback click/tap below.
          return true;
        })()"##).await.unwrap();
        assert_eq!(out, true, "question identity @{width}px");
        // Exercise the native legacy command with a trusted click/tap, then
        // read back the clipboard instead of trusting the status message.
        for selector in [
            "#panel-full-identity .question-identity",
            "#questions-list .question-identity",
        ] {
            let point = browser
            .eval(
                &page,
                r#"(async () => {
          Object.defineProperty(navigator, 'clipboard', { configurable: true, value: undefined });
          const identity = document.querySelector('__IDENTITY__');
          identity.open = true;
          // Keep the feedback size stable while measuring fallback side effects.
          identity.querySelector('[role=status]').textContent = 'Copied full ID.';
          const button = identity.querySelector('button');
          if (identity.closest('dialog')) window.scrollTo({ top: 0, left: 0, behavior: 'instant' });
          else button.scrollIntoView({ block: 'center', behavior: 'instant' });
          await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
          button.focus({ preventScroll: true });
          window.copyProbe = { selector: '__IDENTITY__', id: identity.dataset.questionId, x: scrollX, y: scrollY,
            height: visualViewport.height, count: document.querySelectorAll('textarea').length };
          const rect = button.getBoundingClientRect();
          return { x: rect.x + rect.width / 2, y: rect.y + rect.height / 2 };
        })()"#.replace("__IDENTITY__", selector).as_str(),
            )
            .await
            .unwrap();
            if mobile {
                browser
                    .call(
                        Some(&page.session),
                        "Emulation.setTouchEmulationEnabled",
                        serde_json::json!({ "enabled": true }),
                    )
                    .await
                    .unwrap();
                for kind in ["touchStart", "touchEnd"] {
                    let points = if kind == "touchStart" {
                        serde_json::json!([{ "x": point["x"], "y": point["y"] }])
                    } else {
                        serde_json::json!([])
                    };
                    browser
                        .call(
                            Some(&page.session),
                            "Input.dispatchTouchEvent",
                            serde_json::json!({ "type": kind, "touchPoints": points }),
                        )
                        .await
                        .unwrap();
                }
            } else {
                for kind in ["mousePressed", "mouseReleased"] {
                    browser
                        .call(
                            Some(&page.session),
                            "Input.dispatchMouseEvent",
                            serde_json::json!({ "type": kind, "x": point["x"], "y": point["y"],
                        "button": "left", "clickCount": 1 }),
                        )
                        .await
                        .unwrap();
                }
            }
            browser.wait_for(&page,
            &format!("document.querySelector('{selector} [role=status]').textContent === 'Copied full ID.'"),
            Duration::from_secs(5)).await.unwrap();
            browser
            .call(
                None,
                "Browser.grantPermissions",
                serde_json::json!({
                    "origin": base, "permissions": ["clipboardReadWrite", "clipboardSanitizedWrite"]
                }),
            )
            .await
            .unwrap();
            let native_copy = browser
                .eval(
                    &page,
                    r#"(async () => {
          delete navigator.clipboard;
          const probe = window.copyProbe;
          const copied = await navigator.clipboard.readText();
          delete window.copyProbe;
          const actual = { copied, x: scrollX, y: scrollY, height: visualViewport.height,
            count: document.querySelectorAll('textarea').length,
            focused: document.activeElement === document.querySelector(probe.selector + ' button') };
          if (copied !== probe.id || actual.x !== probe.x || actual.y !== probe.y
              || actual.height !== probe.height || actual.count !== probe.count || !actual.focused) {
            throw new Error('native fallback state: ' + JSON.stringify({ probe, actual }));
          }
          return true;
        })()"#,
                )
                .await
                .unwrap();
            assert_eq!(native_copy, true, "native fallback click/tap @{width}px");
            browser.eval(&page, "deck.closePanel()").await.unwrap();
        }
        browser.close_page(&page).await;
    }
}

common::e2e! {
async fn queue_compact_controls_and_edit_save_fit_and_preserve_drafts() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP queue controls: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let ids = seed_tasks(&queue, &fx.repo, "run");
    // Mark the exercised task as an investigation with recorded findings so
    // title-only editing preserves its result and clicking "Yes, mark done"
    // satisfies the completion contract without needing a merged run.
    queue
        .modify(&ids[1], |t| {
            t.investigation = true;
            t.completion_result = Some(magi::queue::InvestigationResult {
                text: "Confirmed findings".into(),
                instruction_rev: t.instruction_rev,
                recorded_at: jiff::Timestamp::now(),
            });
            true
        })
        .unwrap();
    let original = queue.get(&ids[1]).unwrap();
    let base = serve_with_client_probe(
        &home,
        queue.clone(),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
        ClientProbe::Queue,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    for width in [320, 390, 1280, 1950] {
        let page = browser
            .open_page(&format!("{base}#/queue"), width, 900, width < 400)
            .await
            .expect("page");
        browser
            .wait_for(
                &page,
                "!!document.querySelector('.task-card-actions')",
                Duration::from_secs(30),
            )
            .await
            .expect("queue loaded");
        let result = browser.eval(&page, &format!(r##"(async () => {{
          const id = {id};
          let card = document.querySelector(`#queue-sections li.card[data-task-id="${{id}}"]`);
          const assert = (ok, message) => {{ if (!ok) throw new Error(message); }};
          // A change-stream refresh can observe the saved task before the
          // mutation request releases its claim. Wait for both the visible
          // result and the POST response before starting another mutation.
          const pendingWrites = new Set();
          const nativeFetch = window.fetch;
          window.fetch = (url, options) => {{
            const response = nativeFetch(url, options);
            if (options?.method === 'POST' && url.startsWith(`/api/queue/${{id}}/`)) {{
              pendingWrites.add(response);
              const settled = () => pendingWrites.delete(response);
              response.then(settled, settled);
            }}
            return response;
          }};
          const taskCard = () => document.querySelector(`#queue-sections li.card[data-task-id="${{id}}"]`);
          const clickUntil = (button, ready) => new Promise((resolve, reject) => {{
            const check = () => {{
              if (ready()) {{
                observer.disconnect();
                Promise.all([...pendingWrites]).then(resolve, reject);
              }}
            }};
            const observer = new MutationObserver(check);
            observer.observe(document.body, {{subtree: true, childList: true, attributes: true, characterData: true}});
            try {{ button.click(); check(); }} catch (error) {{ observer.disconnect(); reject(error); }}
          }});
          const visible = e => e.getBoundingClientRect().width > 0 && e.getBoundingClientRect().height > 0;
          const fits = e => {{ const r = e.getBoundingClientRect(), p = card.getBoundingClientRect(); return r.left >= p.left && r.right <= p.right + 1; }};
          assert(!card.querySelector('select'), 'no inline implementers');
          const controls = card.querySelector('.task-card-actions');
          // A phone row keeps one control; priority and editing are in the task's sheet.
          const offered = innerWidth < 720 ? [card.querySelector('.task-action-menu')] : [...controls.children];
          assert(offered.every(visible), 'controls visible on unselected card');
          assert(offered.every(fits), 'controls fit card');
          const step = card.querySelectorAll('.btn-step')[1];
          await clickUntil(step, () => taskCard()?.querySelector('.task-priority-value')?.textContent === 'P1');
          await deck.loadQueue();
          assert(card.querySelector('.task-priority-value').textContent === 'P1', 'priority changes directly');
          const menu = card.querySelector('.task-action-menu');
          menu.querySelector('summary').click();
          card.querySelector('.task-hold-box button').click();
          assert(location.hash === '#/queue', 'arming hold does not navigate when its button is replaced');
          const reason = card.querySelector('.task-hold-box input');
          reason.value = 'waiting on review'; reason.dispatchEvent(new Event('input'));
          reason.focus();
          await deck.loadQueue();
          assert(card.querySelector('.task-hold-box input') === reason && reason.value === 'waiting on review', 'poll preserves reason node');
          assert(document.activeElement === reason, 'poll preserves focus');
          reason.dispatchEvent(new KeyboardEvent('keydown', {{key: 'Escape', bubbles: true}}));
          assert(!menu.open, 'escape closes menu');
          menu.querySelector('summary').click();
          assert(menu.open && reason.value === 'waiting on review', 'reopening preserves confirmation');
          document.querySelector('#queue-h').click();
          assert(!menu.open, 'outside click closes menu');
          menu.querySelector('summary').click();
          await clickUntil(card.querySelectorAll('.task-hold-box button')[1],
            () => taskCard()?.querySelector('.chip')?.textContent.toLowerCase().includes('held'));
          await deck.loadQueue();
          card = document.querySelector(`#queue-sections li.card[data-task-id="${{id}}"]`);
          assert(card.querySelector('.chip').textContent.toLowerCase().includes('held'), 'hold applied');
          await clickUntil(card.querySelector('.task-hold-box button'),
            () => taskCard()?.querySelector('.chip')?.textContent.toLowerCase().includes('queued'));
          await deck.loadQueue();
          card = document.querySelector(`#queue-sections li.card[data-task-id="${{id}}"]`);
          const task = (await (await fetch(`/api/queue/${{id}}`)).json());
          deck.openTaskEdit(task);
          const field = document.querySelector('#task-edit-implementers');
          assert(field.value === '', 'repository default retained');
          document.querySelector('#task-edit-title').value = 'Revised task';
          field.value = '1';
          await deck.loadQueue();
          assert(field.value === '1', 'poll preserves edit draft');
          const dialog = document.querySelector('#task-edit-sheet');
          for (const e of dialog.querySelectorAll('input, textarea, select, #task-edit-save')) {{
            const r = e.getBoundingClientRect(), p = dialog.getBoundingClientRect();
            assert(r.left >= p.left && r.right <= p.right + 1, 'edit field fits sheet');
          }}
          const originalFetch = window.fetch;
          const calls = [];
          // Reference decoration also POSTs while refreshed cards render.
          // Observe and refuse only this task's writes, preserving those reads.
          const isTaskWrite = (url, options) => options?.method === 'POST'
            && url.startsWith(`/api/queue/${{id}}/`);
          window.fetch = async (url, options) => {{
            if (isTaskWrite(url, options)) {{
              calls.push(url);
              return new Response(JSON.stringify({{error: 'Refused'}}), {{status: 409}});
            }}
            return originalFetch(url, options);
          }};
          await deck.saveTaskEdit();
          assert(calls.length === 1 && calls[0].endsWith('/edit'), 'refused edit stops implementers');
          assert(dialog.open && field.value === '1', 'failure retains draft');
          window.fetch = async (url, options) => {{
            if (options?.method === 'POST' && url.endsWith('/implementers')) return new Response(JSON.stringify({{error: 'Count refused'}}), {{status: 409}});
            return originalFetch(url, options);
          }};
          await deck.saveTaskEdit();
          const partialError = document.querySelector('#task-edit-error').textContent;
          assert(dialog.open && partialError.includes('Title and instruction saved'),
            `partial save explained at {width}px: ${{partialError}}`);
          calls.length = 0;
          window.fetch = async (url, options) => {{
            if (isTaskWrite(url, options)) calls.push(url);
            return originalFetch(url, options);
          }};
          await deck.saveTaskEdit();
          window.fetch = originalFetch;
          assert(calls.length === 1 && calls[0].endsWith('/implementers'), 'retry only unsaved field');
          assert(!dialog.open, 'success closes edit');
          const saved = (await (await fetch(`/api/queue/${{id}}`)).json());
          assert(saved.solo && saved.title === 'Revised task', 'combined save persisted');
          card = document.querySelector(`#queue-sections li.card[data-task-id="${{id}}"]`);
          card.querySelector('.task-action-menu').open = true;
          card.querySelector('.task-done-box button').click();
          assert(card.querySelector('.task-done-box .stakes-confirm'), 'done asks for confirmation');
          await clickUntil(card.querySelectorAll('.task-done-box button')[1], () => !taskCard());
          await deck.loadQueue();
          const done = await (await fetch(`/api/queue/${{id}}`)).json();
          assert(done.status_str === 'done', 'done keeps task record');
          assert(!taskCard(), 'Active hides done tasks');
          document.querySelector('#queue-state-chips [data-key=all]').click();
          assert(taskCard()?.querySelector('.chip')?.textContent.toLowerCase().includes('done'),
            'All reveals done tasks');
          card = document.querySelector(`#queue-sections li.card[data-task-id="${{id}}"]`);
          card.querySelector('.task-action-menu').open = true;
          card.querySelector('.task-delete-box button').click();
          assert(card.querySelector('.task-delete-box .stakes-confirm'), 'delete asks for confirmation');
          await clickUntil(card.querySelectorAll('.task-delete-box button')[1], () => !taskCard());
          assert((await fetch(`/api/queue/${{id}}`)).status === 404, 'delete removes record');
          return true;
        }})()"##, id = Value::from(ids[1].as_str()))).await.expect("queue controls and saves");
        assert_eq!(result, true, "queue controls at {width}px");
        // Each viewport starts with the same editable repository-default task.
        let mut task = original.clone();
        queue.put(&mut task).unwrap();
        browser.close_page(&page).await;
    }
}
}

#[tokio::test]
async fn magi_icon_settings_preview_save_reload_and_reset_on_phone() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP MAGI icon settings: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let base = serve(
        &home,
        Queue::at(home.join("queue")),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.unwrap();
    let page = browser
        .open_page(&format!("{base}#/settings"), 390, 844, true)
        .await
        .unwrap();
    let timeout = Duration::from_secs(30);
    browser
        .wait_for(
            &page,
            "!!document.querySelector('.magi-icon-settings input')",
            timeout,
        )
        .await
        .unwrap();
    let result = browser.eval(&page, r#"(async () => {
      const panel = () => document.querySelector('.magi-icon-settings');
      const original = (await (await fetch('/api/magi-icon')).json()).avatar;
      const canvas = document.createElement('canvas'); canvas.width = 24; canvas.height = 24;
      canvas.getContext('2d').fillRect(0, 0, 24, 24);
      const blob = await new Promise(resolve => canvas.toBlob(resolve, 'image/png'));
      const input = panel().querySelector('input');
      const transfer = new DataTransfer(); transfer.items.add(new File([blob], 'phone.png', {type:'image/png'}));
      input.files = transfer.files; input.dispatchEvent(new Event('change'));
      const until = async f => { for(let i=0;i<200;i++) { if(f()) return; await new Promise(r=>setTimeout(r,25)); } throw new Error('UI timeout'); };
      await until(() => panel().querySelector('img').src.startsWith('data:'));
      if ((await (await fetch('/api/magi-icon')).json()).avatar !== original) throw new Error('preview saved before Save');
      panel().querySelector('button').click();
      await until(() => panel().textContent.includes('MAGI icon saved.'));
      const saved = (await (await fetch('/api/magi-icon')).json()).avatar;
      if (saved === original || !panel().querySelector('img').getAttribute('src').includes(saved)) throw new Error('saved preview did not refresh');
      const rect = panel().getBoundingClientRect();
      if (rect.right > document.documentElement.clientWidth + 1 || panel().scrollWidth > panel().clientWidth + 1) throw new Error('phone overflow');
      return saved;
    })()"#).await.unwrap();
    browser.close_page(&page).await;
    let page = browser
        .open_page(&format!("{base}#/settings"), 390, 844, true)
        .await
        .unwrap();
    browser
        .wait_for(
            &page,
            &format!(
                "document.querySelector('.magi-icon-preview')?.getAttribute('src') === {}",
                result
            ),
            timeout,
        )
        .await
        .unwrap();
    browser
        .eval(
            &page,
            "document.querySelectorAll('.magi-icon-settings button')[1].click(); true",
        )
        .await
        .unwrap();
    browser.wait_for(&page, "document.querySelector('.magi-icon-settings').textContent.includes('Built-in MAGI icon restored.')", timeout).await.unwrap();
    assert!(!home.join("magi-icon.data").exists());
    browser.close_page(&page).await;
}

const AVATAR_WAIT: Duration = Duration::from_secs(30);

async fn wait_avatar_status(
    browser: &mut cdp::Browser,
    page: &cdp::Page,
    base: &str,
    label: &str,
    expected: &str,
) {
    let result = browser
        .wait_for(
            page,
            &format!(
                r#"(() => {{
                  const panel = document.querySelector('.avatar-settings');
                  if (!panel || panel.querySelector('input').disabled) return false;
                  const status = panel.querySelector('[role="status"]:last-child').textContent;
                  if (status !== {expected:?}) throw new Error(`Avatar status: ${{status}}`);
                  return true;
                }})()"#
            ),
            AVATAR_WAIT,
        )
        .await;
    result.unwrap_or_else(|error| {
        let requests = diag::Requests::for_url(base).unwrap().snapshot();
        let related: Vec<_> = requests
            .as_array()
            .unwrap()
            .iter()
            .filter(|request| {
                matches!(
                    request["path"].as_str(),
                    Some("/api/avatar-settings" | "/api/talks")
                )
            })
            .collect();
        panic!("{label}: {error}; HTTP: {related:?}");
    });
}

async fn avatar_catalog(browser: &mut cdp::Browser, page: &cdp::Page) -> Value {
    browser
        .eval(
            page,
            r#"(() => {
              window.avatarCatalogRead = null;
              fetch('/api/avatar-settings').then(response => {
                if (!response.ok) throw new Error(`GET avatar settings: ${response.status}`);
                return response.json();
              }).then(
                catalog => { window.avatarCatalogRead = {catalog}; },
                error => { window.avatarCatalogRead = {error: String(error)}; }
              );
            })()"#,
        )
        .await
        .expect("start avatar catalog read");
    browser
        .wait_for(page, "window.avatarCatalogRead !== null", AVATAR_WAIT)
        .await
        .expect("finish avatar catalog read");
    let mut read = browser
        .eval(page, "window.avatarCatalogRead")
        .await
        .expect("read avatar catalog result");
    assert!(read.get("error").is_none(), "avatar catalog: {read}");
    read["catalog"].take()
}

const CHOOSE_AVATAR: &str = r#"(async () => {
  const canvas = document.createElement('canvas'); canvas.width = 24; canvas.height = 24;
  canvas.getContext('2d').fillRect(0, 0, 24, 24);
  const blob = await new Promise(resolve => canvas.toBlob(resolve, 'image/png'));
  const transfer = new DataTransfer(); transfer.items.add(new File([blob], 'phone.png', {type:'image/png'}));
  const input = document.querySelector('.avatar-settings input:not(:disabled)');
  input.files = transfer.files; input.dispatchEvent(new Event('change'));
})()"#;

common::e2e! {
async fn avatar_settings_preview_isolation_reload_and_reset_on_phone() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP avatar settings: no Chrome");
        return;
    };
    // Avatar storage is independent of Git. Load local settings without
    // reading a remote-tracking ref on each catalog and preview request.
    let fixture = tempfile::tempdir().unwrap();
    let repo = fixture.path().join("settings-context");
    std::fs::create_dir(&repo).unwrap();
    std::fs::write(repo.join("magi.toml"), "[repos]\nroots = []\n").unwrap();
    let home = fixture.path().join("magi-home");
    let base = serve(
        &home,
        Queue::at(home.join("queue")),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &repo,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.unwrap();
    let page = browser
        .open_page(&format!("{base}#/settings"), 390, 844, true)
        .await
        .unwrap();
    browser.wait_for(
        &page,
        r#"!!document.querySelector('#settings-repo:not(:disabled)') &&
           !!document.querySelector('.avatar-settings option[value="persona:rei"]') &&
           !!document.querySelector('.avatar-settings input:not(:disabled)')"#,
        AVATAR_WAIT,
    ).await.expect("load the avatar catalog and file picker");
    let original = avatar_catalog(&mut browser, &page).await["operator"].take();
    browser.eval(&page, CHOOSE_AVATAR).await.expect("choose operator image");
    wait_avatar_status(&mut browser, &page, &base, "preview operator image", "Preview ready. Save to apply.").await;
    assert_eq!(avatar_catalog(&mut browser, &page).await["operator"], original, "preview saved before Save");
    browser.eval(&page, r#"(() => {
      const panel = document.querySelector('.avatar-settings');
      if (!panel.querySelector('img').src.startsWith('data:')) throw new Error('operator preview missing');
      panel.querySelector('button:first-child:not(:disabled)').click();
    })()"#).await.expect("inspect and save operator preview");
    wait_avatar_status(&mut browser, &page, &base, "save operator avatar", "Avatar saved.").await;
    let result = avatar_catalog(&mut browser, &page).await["operator"].take();
    assert_ne!(result, original, "operator URL unchanged after save");
    browser.eval(&page, &format!(r#"(() => {{
      const panel = document.querySelector('.avatar-settings');
      if (!panel.querySelector('img').getAttribute('src').includes({result})) throw new Error('saved preview did not refresh');
      const rect = panel.getBoundingClientRect();
      if (rect.right > document.documentElement.clientWidth + 1 || panel.scrollWidth > panel.clientWidth + 1) throw new Error('phone overflow');
    }})()"#)).await.expect("check saved operator avatar and phone layout");
    browser.eval(&page, r#"(() => {
      const select = document.querySelector('#avatar-target');
      select.value = 'persona:rei'; select.dispatchEvent(new Event('change'));
      const panel = document.querySelector('.avatar-settings');
      if (!panel.querySelector('button').disabled) throw new Error('operator draft leaked');
    })()"#).await.expect("switch to persona and check draft isolation");
    browser.eval(&page, CHOOSE_AVATAR).await.expect("choose persona image");
    wait_avatar_status(&mut browser, &page, &base, "preview persona image", "Preview ready. Save to apply.").await;
    browser.eval(&page, r#"(() => {
      const panel = document.querySelector('.avatar-settings');
      if (!panel.querySelector('img').src.startsWith('data:')) throw new Error('persona preview missing');
      panel.querySelector('button:first-child:not(:disabled)').click();
    })()"#).await.expect("inspect and save persona preview");
    wait_avatar_status(&mut browser, &page, &base, "save persona avatar", "Avatar saved.").await;
    let catalog = avatar_catalog(&mut browser, &page).await;
    assert_eq!(catalog["operator"], result, "persona save changed operator");
    let avatar = |catalog: &Value, id: &str| {
        catalog["personas"].as_array().unwrap().iter()
            .find(|persona| persona["id"] == id).expect("persona in catalog")["avatar"].clone()
    };
    let rei_url = avatar(&catalog, "rei");
    assert_ne!(rei_url, avatar(&catalog, "asuka"), "persona isolation");
    browser.eval(&page, r#"(() => {
      document.querySelector('.avatar-settings button:nth-child(2):not(:disabled)').click();
    })()"#).await.expect("reset Rei avatar");
    wait_avatar_status(&mut browser, &page, &base, "reset persona avatar", "Built-in avatar restored.").await;
    let reset = avatar_catalog(&mut browser, &page).await;
    assert_ne!(avatar(&reset, "rei"), rei_url, "reset URL unchanged");
    browser.eval(&page, r#"(() => {
      const sel = document.querySelector('#avatar-target');
      sel.value = 'operator'; sel.dispatchEvent(new Event('change'));
      const invalid = new DataTransfer(); invalid.items.add(new File(['bad'], 'bad.png', {type:'image/png'}));
      const input = document.querySelector('.avatar-settings input:not(:disabled)');
      input.files = invalid.files; input.dispatchEvent(new Event('change'));
    })()"#).await.expect("choose an invalid operator image");
    browser.wait_for(&page, r#"(() => {
      const panel = document.querySelector('.avatar-settings');
      const status = panel.querySelector('[role="status"]:last-child').textContent;
      return !panel.querySelector('input').disabled && status !== '' &&
        status !== 'Avatar saved.' && status !== 'Preparing preview…';
    })()"#, AVATAR_WAIT).await.expect("finish decoding the invalid image");
    assert_eq!(avatar_catalog(&mut browser, &page).await["operator"], result, "invalid image corrupted save");
    browser.eval(&page, r#"(() => {
      const panel = document.querySelector('.avatar-settings');
      if (!panel.querySelector('button').disabled) throw new Error('invalid image accepted');
      for (const button of panel.querySelectorAll('button')) if (button.getBoundingClientRect().height < (matchMedia('(min-width: 720px) and (pointer: fine)').matches ? 24 : 44)) throw new Error('small touch target');
    })()"#).await.expect("check invalid upload and touch targets");
    browser.close_page(&page).await;
    let page = browser
        .open_page(&format!("{base}#/settings"), 390, 844, true)
        .await
        .unwrap();
    browser
        .wait_for(
            &page,
            &format!(
                "!!document.querySelector('#settings-repo:not(:disabled)') && document.querySelector('.avatar-settings .magi-icon-preview')?.getAttribute('src') === {}",
                result
            ),
            AVATAR_WAIT,
        )
        .await
        .unwrap();
    browser
        .eval(
            &page,
            "document.querySelector('.avatar-settings button:nth-child(2):not(:disabled)').click()",
        )
        .await
        .unwrap();
    wait_avatar_status(&mut browser, &page, &base, "reset reloaded operator avatar", "Built-in avatar restored.").await;
    assert!(!home.join("avatars/operator.data").exists());
    browser.close_page(&page).await;
}
}

#[tokio::test]
async fn chat_notification_display_hides_machine_context_on_phone_and_desktop() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP notification display: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let talks = Talks::at(home.join("talks"));
    let mut conversation = talk::begin(&talks, &fx.config, fx.repo.clone(), None).unwrap();
    talk::record(&mut conversation, &talks, "Report the result", vec![]).unwrap();
    let mut task = Task::new(
        "Notification example".into(),
        "Change".into(),
        fx.repo.clone(),
        Source::Agent {
            run: conversation.id.clone(),
            node: magi::queue::CHAT_NODE.into(),
        },
    );
    task.start("example-run".into());
    task.succeed(magi::queue::CompletionContext::new(
        magi::queue::CompletionActor::Cli,
        None,
        &home,
        &task,
    ));
    queue.put(&mut task).unwrap();
    magi::chat_notify::sweep(&queue, &talks, &home, None);
    talk::drain(&mut conversation, &talks).unwrap();
    let watch = magi::prompt::chat_watch_notice(
        "watch-123",
        "exit status 7",
        "<script>untrusted output</script>",
    );
    talk::queue_once(&mut conversation, &talks, &watch, "old-watch").unwrap();
    talk::drain(&mut conversation, &talks).unwrap();
    talk::record_reply(
        &mut conversation,
        &talks,
        "Explain that",
        vec![],
        Some(talk::ReplyTarget {
            turn: 1,
            message: 0,
        }),
    )
    .unwrap();
    talk::queue_once(&mut conversation, &talks, &watch, "queued-watch").unwrap();
    let id = conversation.id;
    let base = serve(&home, queue, talks, home.join("runs"), &fx.repo).await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("launch browser");
    for (width, height, mobile) in [(1280, 900, false), (390, 844, true)] {
        let page = browser
            .open_page(&format!("{base}#/chat/{id}"), width, height, mobile)
            .await
            .unwrap();
        browser
            .wait_for(
                &page,
                "document.querySelectorAll('.notification-facts').length === 3",
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        let result = browser.eval(&page, r##"(() => {
          const assert = (ok, message) => { if (!ok) throw new Error(message); };
          const text = document.querySelector('#talk-turns').innerText + document.querySelector('#talk-pending').innerText;
          assert(!/automatic report|not a message from the operator|Tell the operator|Do not file new tasks/.test(text), 'machine context hidden');
          const report = document.querySelector('#talk-message-1-0');
          assert(report.dataset.who === 'system', 'MAGI bubble');
          assert(report.innerText.includes('MAGI') && report.innerText.includes('done'), 'sender and status');
          assert(report.querySelector('a[href^="#/tasks/"]'), 'task link');
          const output = document.querySelector('#talk-message-2-0 details');
          assert(output && !output.open && !output.querySelector('script'), 'output collapsed and escaped');
          output.open = true;
          assert(output.innerText.includes('<script>untrusted output</script>'), 'literal output');
          report.querySelector('button').click();
          const excerpt = document.querySelector('#talk-reply-preview').innerText;
          assert(excerpt.includes('MAGI') && !excerpt.includes('automatic report'), 'composer excerpt');
          for (const card of document.querySelectorAll('.notification-facts')) {
            const r = card.getBoundingClientRect();
            assert(r.left >= 0 && r.right <= innerWidth + 1 && card.scrollWidth <= card.clientWidth + 1, 'facts fit viewport');
          }
          return true;
        })()"##).await.expect("notification display assertions");
        assert_eq!(result, true, "notifications at {width}px");
        browser.close_page(&page).await;
    }
}

/// Task inquiries retain their navigation independently of read and settlement.
#[tokio::test]
async fn pending_chat_links_survive_closed_chats_and_explicit_settlement() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "CI requires Chrome");
        return;
    };
    let fx = common::fixture(common::home_lock().await, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("pending-chat-links");
    let talks = Talks::at(home.join("talks"));
    let mut chat = talk::begin(&talks, &fx.config, fx.repo.clone(), Some("alpha")).unwrap();
    let queue = Queue::at(home.join("queue"));
    let mut task = Task::new(
        "Pending task".into(),
        "Work".into(),
        fx.repo.clone(),
        Source::Human,
    );
    task.chat = Some(chat.id.clone());
    queue.put(&mut task).unwrap();
    let outbox = magi::task_inquiry::Outbox::at(&home);
    let inquiry = outbox
        .file(
            &task,
            None,
            "implement".into(),
            "方針を相談",
            "元の問い合わせの詳細",
        )
        .unwrap();
    outbox.deliver(&queue, &talks, &inquiry.id).unwrap();
    outbox.update_decision(&inquiry.id, |decision| {
        decision.fail("Saved reply has no confirmed effect receipt. Inspect the outcome before explicit settlement.")
    }).unwrap();
    talk::drain(&mut chat, &talks).unwrap();
    for index in 0..20 {
        talk::record(&mut chat, &talks, &format!("Later message {index}"), vec![]).unwrap();
    }
    talk::close(&mut chat, &talks).unwrap();
    let base = serve(&home, queue, talks.clone(), home.join("runs"), &fx.repo).await;
    let mut browser = cdp::Browser::launch(&chrome).await.unwrap();
    for (width, height, mobile) in [(1280, 900, false), (390, 844, true), (320, 640, true)] {
        let page = browser
            .open_page(&format!("{base}#/decisions"), width, height, mobile)
            .await
            .unwrap();
        browser
            .wait_for(
                &page,
                "document.querySelectorAll('#decisions-checks .decision-card').length === 1",
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        let result = browser.eval(&page, r##"(() => {
          const card = document.querySelector('#decisions-checks .decision-card');
          const bounds = card.getBoundingClientRect();
          const links = [...card.querySelectorAll('a')];
          if (bounds.left < 0 || bounds.right > innerWidth) throw new Error('card overflow');
          if (!links.every(link => link.getBoundingClientRect().height >= (matchMedia('(min-width: 720px) and (pointer: fine)').matches ? 24 : 44))) throw new Error('small tap target');
          const inquiry = links.find(link => link.hash.includes('/inquiry/'));
          if (!inquiry || !links.some(link => link.hash.startsWith('#/tasks/'))) throw new Error('missing ownership links');
          const count = document.querySelector('#decisions-count').innerText;
          if (count !== '0 owner choices · 1 receipt verification · 0 resolved (history)') throw new Error('ambiguous counts');
          if (document.title !== 'Pending decisions — magi') throw new Error('document title');
          const chrome = ['#decisions-h', '#decisions-count', '.rail-link[data-nav="decisions"]', '.dock-item[data-nav="decisions"]'];
          for (const selector of chrome) {
            if (/[\u3040-\u30ff\u3400-\u9fff]/u.test(document.querySelector(selector).textContent)) throw new Error('translated product chrome');
          }
          if (getComputedStyle(card.querySelector('h2')).textTransform !== 'none') throw new Error('owner heading uppercased');
          for (const details of card.querySelectorAll('details')) details.open = true;
          for (const control of document.querySelectorAll('#view-decisions a, #view-decisions button, #view-decisions summary')) {
            if (!control.getClientRects().length) continue;
            const r = control.getBoundingClientRect();
            if (Math.min(r.height, r.width) < (matchMedia('(min-width: 720px) and (pointer: fine)').matches ? 24 : 44)) throw new Error('small decision control');
            if (r.left < 0 || r.right > innerWidth + 1) throw new Error('decision control overflow');
          }
          if (document.documentElement.scrollWidth > innerWidth) throw new Error('page overflow');
          inquiry.focus();
          if (!inquiry.matches(':focus-visible') || getComputedStyle(inquiry).outlineStyle === 'none') throw new Error('missing keyboard focus');
          if (!card.innerText.includes('outcome unconfirmed')) throw new Error('saved reply looks complete');
          return true;
        })()"##).await.unwrap();
        assert_eq!(result, true);
        if let Ok(dir) = std::env::var("MAGI_DECISIONS_EVIDENCE") {
            std::fs::create_dir_all(&dir).unwrap();
            let shot = browser
                .call(
                    Some(&page.session),
                    "Page.captureScreenshot",
                    serde_json::json!({"format": "png", "captureBeyondViewport": true}),
                )
                .await
                .unwrap();
            std::fs::write(
                std::path::Path::new(&dir).join(format!("pending-decisions-{width}.png.base64")),
                shot["data"].as_str().unwrap(),
            )
            .unwrap();
        }
        browser
            .eval(
                &page,
                "document.querySelector('#decisions-checks a[href*=\"/inquiry/\"]').click()",
            )
            .await
            .unwrap();
        browser.wait_for(&page, "document.querySelector('#talk-inquiry')?.hidden === false && document.querySelector('#talk-inquiry').innerText.includes('元の問い合わせの詳細')", Duration::from_secs(30)).await.unwrap();
        assert_eq!(
            outbox.get(&inquiry.id).unwrap().decision.unwrap().status,
            magi::task_decision::Status::RetryNeeded
        );
        assert!(
            !talks.get(&chat.id).unwrap().status.open(),
            "navigation is not reopening or settlement"
        );
        assert!(console_problems(&browser.take_events(&page.session)).is_empty());
        browser.close_page(&page).await;
    }
    outbox
        .settle(
            &inquiry.id,
            &chat.id,
            "Owner explicitly confirms no further effect is necessary",
            None,
        )
        .unwrap();
    let page = browser
        .open_page(&format!("{base}#/decisions"), 390, 844, true)
        .await
        .unwrap();
    // Navigation can return before the new document has mounted these elements.
    browser.wait_for(&page, "document.querySelector('#decisions-history')?.hidden === false && document.querySelectorAll('#decisions-list .decision-card').length === 0 && document.querySelectorAll('#decisions-resolved .decision-card').length === 1", Duration::from_secs(30)).await.unwrap();
    assert_eq!(
        browser
            .eval(
                &page,
                "document.querySelector('#decisions-count').textContent"
            )
            .await
            .unwrap(),
        "0 owner choices · 0 receipt verification · 1 resolved (history)"
    );
    assert_eq!(
        browser
            .eval(
                &page,
                "document.querySelector('#decisions-history summary').textContent"
            )
            .await
            .unwrap(),
        "Resolved history (1)"
    );
    browser.eval(&page, "document.querySelector('#decisions-history summary').click(); document.querySelector('#decisions-resolved a[href*=\"/inquiry/\"]').click()").await.unwrap();
    browser.wait_for(&page, "document.querySelector('#talk-inquiry')?.hidden === false && document.querySelector('#talk-inquiry').innerText.includes('Resolved')", Duration::from_secs(30)).await.unwrap();
    assert!(!talks.get(&chat.id).unwrap().status.open());
    browser.close_page(&page).await;
}

#[tokio::test]
async fn loop_version_details_stay_compact_and_preserve_toggle_state() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP loop versions: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let base = serve_with_client_probe(
        &home,
        Queue::at(home.join("queue")),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
        ClientProbe::Upgrade,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.unwrap();
    for (width, height, mobile) in [(390, 844, true), (1280, 900, false)] {
        let page = browser
            .open_page(&base, width, height, mobile)
            .await
            .unwrap();
        browser
            .wait_for(&page, "!!window.deck", Duration::from_secs(30))
            .await
            .unwrap();
        let result = browser.eval(&page, r##"(async () => {
          const check = (ok, why) => { if (!ok) throw new Error(why); };
          deck.state.health = null; deck.state.healthError = null; deck.renderLoop();
          const webVersion = document.getElementById('loop-web-version');
          check(webVersion.hidden && !webVersion.textContent, 'connecting hides web version');
          check(document.getElementById('loop-info').textContent === 'i', 'connecting preserves info icon');
          const health = {version:'0.1.0', loop:{running:true}, daemon:{idle:true},
            update:{available:true, to:'v0.2.0'}, jobs:[
              {kind:'scheduler', key:'serve', version:'0.1.0', generation:'web', pid:1},
              {kind:'task', key:'task-1', queue_owned:true, version:' v0.1.0 ', generation:'worker', pid:2},
              {kind:'chat', key:'chat-1', version:'starting'}, {kind:'task', key:'task-2'}]};
          deck.state.health = health; deck.renderLoop();
          await new Promise(resolve => requestAnimationFrame(resolve));
          const info = document.getElementById('loop-info');
          const detail = document.getElementById('loop-detail');
          const box = document.getElementById('daemon');
          const hash = location.hash;
          const compact = () => {
            const r = box.getBoundingClientRect();
            const controls = [...document.querySelectorAll('#loop-controls > *, .daemon-dot')].filter(e => !e.hidden);
            const rects = controls.map(e => e.getBoundingClientRect());
            check(r.height <= 42, 'status must occupy one line: ' + r.height);
            check(box.scrollWidth <= box.clientWidth && r.right <= innerWidth, 'header overflow');
            if (innerWidth >= 1280) {
              const versionRect = webVersion.getBoundingClientRect(), infoRect = info.getBoundingClientRect();
              check(Math.abs(versionRect.top + versionRect.height/2 - (infoRect.top + infoRect.height/2)) < 3, 'web version shares info button line');
              check(versionRect.width > 0 && versionRect.right <= infoRect.left, 'web version visibly precedes info button');
            }
            for (const [i, rect] of rects.entries()) {
              check(rect.left >= 0 && rect.right <= innerWidth, 'control outside viewport');
              check(Math.abs(rect.top + rect.height/2 - (rects[0].top + rects[0].height/2)) < 2, 'controls must share one line');
              for (const other of rects.slice(i+1)) check(rect.right <= other.left || other.right <= rect.left, 'controls overlap');
            }
          };
          check(!webVersion.hidden && webVersion.textContent === 'v0.1.0', 'collapsed web version only');
          check(webVersion.tagName === 'SPAN' && webVersion.nextElementSibling === info, 'version directly precedes info');
          const fullyReadable = () => check(webVersion.clientWidth >= webVersion.scrollWidth && webVersion.clientWidth > 0, 'normal version is fully readable');
          check(info.tagName === 'BUTTON' && info.type === 'button' && info.getAttribute('aria-controls') === detail.id, 'native toggle');
          check(info.textContent === 'i' && info.getAttribute('aria-expanded') === 'false' && detail.hidden, 'initially compact');
          check(!document.querySelector('#loop-more, #loop-version, #loop-version-detail'), 'old ids are gone');
          check([...document.querySelectorAll('.daemon button')].filter(b => !b.hidden && b.textContent === 'i').length === 1, 'exactly one visible info button');
          check(info.getAttribute('aria-label') === 'Show details', 'closed label');
          check(!info.dataset.mismatch && !info.getAttribute('aria-label').includes('versions differ'), 'v prefix normalized; unknown and starting versions ignored');
          const why = document.getElementById('loop-why');
          const detailWhy = document.getElementById('loop-detail-why');
          const detailVersion = document.getElementById('loop-detail-version');
          const expanded = (open, label) => {
            check(!info.hidden && detail.hidden === !open && info.getAttribute('aria-expanded') === String(open), label);
          };
          // Exercise both content sources independently, retaining the user's
          // intent even when a refresh temporarily removes all content.
          for (const open of [false, true]) {
            if (open) info.click();
            health.version = ''; deck.renderLoop();
            expanded(open, 'status-only preserves toggle state');
            check(webVersion.hidden && !webVersion.textContent, 'empty version hides compact text');
            check(!detailWhy.hidden && detailWhy.textContent === why.textContent && detailVersion.hidden, 'status-only sections');
            health.version = ' v0.1.0 '; deck.renderLoop();
            check(!webVersion.hidden && webVersion.textContent === 'v0.1.0', 'compact version normalizes prefix and whitespace');
            health.version = '0.1.0'; deck.renderLoop();
            why.hidden = true;
            await new Promise(resolve => requestAnimationFrame(resolve));
            expanded(open, 'version-only preserves toggle state');
            check(detailWhy.hidden && !detailVersion.hidden, 'version-only sections');
            why.hidden = false; why.textContent = 'Changed outside health rendering';
            await new Promise(resolve => requestAnimationFrame(resolve));
            expanded(open, 'external status writes preserve toggle state');
            check(!detailWhy.hidden && detailWhy.textContent === why.textContent, 'external status writes synchronize');
            deck.state.healthError = 'offline'; deck.renderLoop();
            check(webVersion.hidden && !webVersion.textContent, 'offline hides compact version');
            check(info.hidden && detail.hidden && info.getAttribute('aria-expanded') === 'false', 'offline hides details');
            deck.state.healthError = null; deck.renderLoop();
            expanded(open, 'reconnect restores toggle state');
            check(!webVersion.hidden && webVersion.textContent === 'v0.1.0', 'reconnect restores compact version');
            deck.state.health = null; deck.renderLoop();
            check(webVersion.hidden && !webVersion.textContent, 'missing health hides compact version');
            check(info.hidden && detail.hidden && info.getAttribute('aria-expanded') === 'false', 'empty refresh hides details');
            deck.state.health = health; deck.renderLoop();
            expanded(open, 'returning content restores toggle state');
          }
          info.click();
          const normalColor = getComputedStyle(info).color;
          for (const id of ['loop-toggle', 'loop-park', 'loop-upgrade']) check(!document.getElementById(id).hidden, id + ' visible');
          compact();
          if (innerWidth >= 1280) fullyReadable();
          health.jobs[1].version = '0.0.9'; deck.renderLoop();
          check(info.dataset.mismatch === 'yes' && info.getAttribute('aria-label').includes('versions differ'), 'mismatch marker');
          const mismatchStyle = getComputedStyle(info);
          check(mismatchStyle.color !== normalColor && mismatchStyle.borderTopColor === mismatchStyle.color && mismatchStyle.color === getComputedStyle(info, '::after').backgroundColor, 'mismatch colors text and border amber');
          compact();
          check(webVersion.textContent === 'v0.1.0' && getComputedStyle(webVersion).color !== mismatchStyle.color, 'mismatch stays on info button');
          const jobs = health.jobs, update = health.update;
          health.jobs = []; health.update = {available:false};
          health.version = '0.197.0'; deck.renderLoop();
          compact(); fullyReadable();
          health.version = '0.197.0-' + 'long-build-metadata'.repeat(30); deck.renderLoop();
          compact();
          check(webVersion.scrollWidth > webVersion.clientWidth && getComputedStyle(webVersion).textOverflow === 'ellipsis', 'long version truncates');
          health.version = '0.1.0'; health.jobs = jobs; health.update = update; deck.renderLoop();
          info.click();
          check(!detail.hidden && info.getAttribute('aria-expanded') === 'true' && info.getAttribute('aria-label').startsWith('Hide details'), 'tap opens');
          check(detail.getBoundingClientRect().top >= document.getElementById('loop-controls').getBoundingClientRect().bottom, 'details below controls');
          check(detail.textContent.includes('web v0.1.0') && detail.textContent.includes('serve v0.1.0') && detail.textContent.includes('task task-1: v0.0.9'), 'version breakdown');
          check(!document.getElementById('loop-detail-version').hidden && document.getElementById('loop-detail-why').hidden === !document.getElementById('loop-why').textContent.trim(), 'panel sections follow content');
          info.focus(); deck.renderLoop();
          check(!detail.hidden && document.activeElement === info, 'refresh preserves expansion and focus');
          deck.state.healthError = 'offline'; deck.renderLoop();
          check(info.hidden && detail.hidden && info.getAttribute('aria-expanded') === 'false', 'offline hides details');
          deck.state.healthError = null; deck.renderLoop();
          check(!detail.hidden, 'reconnect preserves expansion intent');
          info.focus();
          check(location.hash === hash, 'toggle does not navigate');
          return true;
        })()"##).await.expect("loop version layout assertions");
        assert_eq!(result, true, "loop versions at {width}px");
        // Include text so CDP emits the character event used by native Enter activation.
        for (key, code, vk, text, expanded) in [
            ("Enter", "Enter", 13, "\r", "false"),
            (" ", "Space", 32, " ", "true"),
        ] {
            for kind in ["keyDown", "keyUp"] {
                browser
                    .call(
                        Some(&page.session),
                        "Input.dispatchKeyEvent",
                        serde_json::json!({
                            "type": kind, "key": key, "code": code, "windowsVirtualKeyCode": vk,
                            "text": if kind == "keyDown" { text } else { "" },
                            "unmodifiedText": if kind == "keyDown" { text } else { "" },
                        }),
                    )
                    .await
                    .unwrap();
            }
            let value = browser
                .eval(
                    &page,
                    "document.getElementById('loop-info').getAttribute('aria-expanded')",
                )
                .await
                .unwrap();
            assert_eq!(value, expanded, "keyboard toggle at {width}px");
        }
        let result = browser.eval(&page, r##"(() => {
          const check = (ok, why) => { if (!ok) throw new Error(why); };
          const info = document.getElementById('loop-info');
          const detail = document.getElementById('loop-detail');
          const controls = document.getElementById('loop-controls');
          const stop = document.getElementById('loop-toggle');
          stop.click(); deck.renderLoop();
          check(stop.dataset.armed === 'yes' && stop.textContent.includes('Stop claiming'), 'stop confirmation preserved');
          check(getComputedStyle(controls).gridRowStart === '3', 'confirmation controls keep separate row');
          check(document.getElementById('loop-why').getBoundingClientRect().bottom <= controls.getBoundingClientRect().top, 'confirmation explanation above controls');
          check(document.getElementById('loop-detail-why').hidden && !document.getElementById('loop-detail-why').textContent.trim(), 'confirmation explanation not duplicated in panel');
          check(detail.getBoundingClientRect().top >= controls.getBoundingClientRect().bottom, 'details below confirmation');
          deck.state.health.upgrade = {stage:'downloading', to:'v0.2.0'};
          deck.renderLoop();
          check(document.getElementById('daemon').dataset.state === 'upgrading', 'upgrade progress state');
          check(document.querySelector('.daemon-text').textContent.includes('Replacing the binary.'), 'upgrade progress label');
          check(stop.hidden && document.getElementById('loop-park').hidden && document.getElementById('loop-upgrade').hidden, 'upgrade controls unchanged');
          check(!detail.hidden, 'upgrade refresh preserves details');
          deck.state.health.upgrade = {stage:'failed', detail:'Download interrupted', to:'v0.2.0'};
          deck.renderLoop();
          check(document.getElementById('daemon').dataset.upgradeFailed === 'yes', 'failed upgrade stays expanded');
          check(document.getElementById('loop-why').getBoundingClientRect().top >= controls.getBoundingClientRect().bottom, 'failure explanation stays below controls');
          check(controls.scrollWidth <= controls.clientWidth && controls.getBoundingClientRect().right <= innerWidth, 'failure controls fit viewport');
          check(!document.getElementById('loop-web-version').hidden && !detail.hidden, 'failure retains version and details');
          return true;
        })()"##).await.expect("confirmation and upgrade layout assertions");
        assert_eq!(result, true, "confirmation and upgrade at {width}px");
        browser.close_page(&page).await;
    }
}

#[tokio::test]
async fn upgrade_failures_remain_readable_and_retryable_on_phone() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP upgrade UI: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let base = serve_with_client_probe(
        &home,
        Queue::at(home.join("queue")),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
        ClientProbe::Upgrade,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.unwrap();
    let page = browser.open_page(&base, 390, 844, true).await.unwrap();
    let result = browser.eval(&page, r##"(async () => {
      while (!window.deck) await new Promise(r => setTimeout(r, 20));
      const assert = (ok, why) => { if (!ok) throw new Error(why); };
      const health = {version:'0.1.0', loop:{}, daemon:{}, update:{available:true, to:'v0.2.0'}, upgrade:{stage:'done', to:'v0.1.0'}};
      deck.state.health = health;
      deck.renderLoop();
      const button = document.getElementById('loop-upgrade');
      const box = document.getElementById('upgrade-error');
      const text = document.getElementById('upgrade-error-text');
      const attempt = async () => { await deck.upgrade(); await deck.upgrade(); };
      const reason = '<img src=x onerror=alert(1)> ' + 'GitHub API rate limit exceeded '.repeat(20);
      let calls = 0, release;
      window.fetch = async () => { calls++; return await new Promise(r => { release = r; }); };
      await deck.upgrade();
      const pending = deck.upgrade();
      await Promise.resolve();
      deck.renderLoop();
      assert(button.disabled, 'redraw preserves sending state');
      await deck.upgrade();
      assert(calls === 1, 'no duplicate POST while sending');
      release(new Response(JSON.stringify({error:reason,retry_after_secs:120,retry_at:2000000000}), {status:500}));
      await pending;
      assert(!box.hidden && text.textContent.includes(reason), 'full JSON reason visible');
      assert(!box.querySelector('img') && text.textContent.includes('Retry after'), 'safe text and retry timing');
      window.fetch = async () => new Response(JSON.stringify(health));
      await deck.loadHealth();
      deck.ok(); deck.renderLoop();
      assert(!box.hidden, 'normal health polling retains failure over previous done');
      const rect = box.getBoundingClientRect();
      assert(rect.width <= 390 && box.scrollWidth <= box.clientWidth && text.clientHeight > 100, 'phone wraps full message');
      document.getElementById('upgrade-error-dismiss').click();
      deck.renderLoop();
      assert(box.hidden, 'explicit dismissal survives redraw');
      for (const [reply, expected] of [
        [() => new Response('Proxy unavailable', {status:502, headers:{'Retry-After':'60'}}), '502'],
        [() => { throw new Error('Network disconnected'); }, 'Network disconnected']
      ]) {
        window.fetch = async () => reply();
        await attempt();
        deck.ok(); deck.renderLoop();
        assert(!box.hidden && text.textContent.includes(expected), 'HTTP/network failure retained');
        assert(!button.disabled, 'retry enabled after failure');
      }
      deck.state.health = health;
      // Health carries the pre-progress failure independently of old done.
      health.upgrade_request_error = {error:'Retained release check failure', occurred_at:'now'};
      // A successfully accepted retry clears local and stale server failures.
      window.fetch = async () => new Response(JSON.stringify({to:'v0.2.0', detail:'Accepted'}), {status:202});
      await attempt(); deck.renderLoop();
      assert(box.hidden, 'accepted retry clears stale errors');
      health.upgrade_request_error = {error:'New request failure', occurred_at:'later'};
      deck.renderLoop();
      assert(!box.hidden && text.textContent.includes('New request failure'), 'health restores request failure');
      health.upgrade = {stage:'downloading', to:'v0.2.0'};
      deck.renderLoop();
      assert(box.hidden, 'active progress wins over response loss or stale failure');
      return true;
    })()"##).await.expect("upgrade UI behavior");
    assert_eq!(result, true);
    browser.close_page(&page).await;
}

/// Task progress uses the detail snapshot, refreshes on queue changes, and
/// remains actionable without expanding the transcript or task panel first.
#[tokio::test]
async fn chat_task_progress_refreshes_and_survives_operation_races() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP chat task progress: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let talks = Talks::at(home.join("talks"));
    let mut chat = talk::begin(&talks, &fx.config, fx.repo.clone(), None).expect("chat");
    let mut tasks: Vec<_> = (0..7)
        .map(|i| {
            let mut task = Task::new(
                format!("Task {i}"),
                "instruction".into(),
                fx.repo.clone(),
                Source::Agent {
                    run: chat.id.clone(),
                    node: "chat".into(),
                },
            );
            queue.put(&mut task).expect("task");
            task
        })
        .collect();
    let base = serve_with_client_probe(
        &home,
        queue.clone(),
        talks.clone(),
        home.join("runs"),
        &fx.repo,
        ClientProbe::Connection,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    for (width, height, mobile) in [(1280, 900, false), (390, 844, true)] {
        for (task, status) in tasks.iter_mut().zip([
            TaskStatus::Done,
            TaskStatus::Queued,
            TaskStatus::Running,
            TaskStatus::Held,
            TaskStatus::Failed,
            TaskStatus::Blocked,
            TaskStatus::Parked,
        ]) {
            task.status = status;
            queue.put(task).expect("status");
        }
        let page = browser
            .open_page(&format!("{base}#/chat/{}", chat.id), width, height, mobile)
            .await
            .expect("page");
        browser
            .wait_for(&page, "!!window.deck", Duration::from_secs(30))
            .await
            .expect("client");
        browser
            .eval(
                &page,
                &format!(
                    r#"(async () => {{
            deck.state.route = {{ name: 'talk', id: {id:?} }};
            deck.state.talkDetail = {{ id: {id:?}, talk: null }};
            document.getElementById('view-talk').hidden = false;
            await deck.loadTalk({id:?});
            const health = await (await fetch('/api/health')).json();
            await deck.applyRevisions_(health);
        }})()"#,
                    id = chat.id
                ),
            )
            .await
            .expect("load chat");
        let got = browser.eval(&page, r#"(() => {
            const panel = document.getElementById('talk-tasks-panel');
            const status = document.getElementById('talk-task-progress');
            const button = document.getElementById('talk-task-progress-open');
            const out = { text: status.textContent, folded: !panel.open };
            const r = status.getBoundingClientRect();
            out.fits = r.width > 0 && r.left >= 0 && r.right <= innerWidth
                && status.scrollWidth <= status.clientWidth;
            button.click();
            out.open = panel.open;
            out.focused = document.activeElement === document.querySelector('#talk-tasks a');
            const first = document.querySelector('#talk-tasks a').getBoundingClientRect();
            out.reachable = first.top >= 0 && first.bottom <= innerHeight;
            out.links = [...document.querySelectorAll('#talk-tasks a')].map(a => a.getAttribute('href'));
            out.first = document.querySelector('#talk-tasks a').textContent;
            out.summary = document.getElementById('talk-tasks-count').textContent;
            return out;
        })()"#).await.expect("measure progress");
        assert!(got["text"].as_str().unwrap().contains("Tasks 1/7"), "{got}");
        for key in ["folded", "fits", "open", "focused", "reachable"] {
            assert_eq!(got[key], true, "@{width} {key}: {got}");
        }
        assert!(
            got["summary"].as_str().unwrap().contains("1 blocked"),
            "{got}"
        );
        assert!(
            !got["first"].as_str().unwrap().contains("Task 0"),
            "unfinished first: {got}"
        );
        let links = got["links"].as_array().unwrap();
        assert_eq!(links.len(), tasks.len());
        for task in &tasks {
            assert!(links.contains(&serde_json::json!(format!("#/tasks/{}", task.id))));
        }
        for task in &mut tasks {
            task.status = TaskStatus::Done;
            queue.put(task).expect("done");
        }
        // Apply each monitor snapshot to completion. loadHealth deliberately
        // leaves revision reads in the background; those reads must not spill
        // into the request count for the next event.
        browser
            .wait_for(
                &page,
                r#"(async () => {
                    const health = await (await fetch('/api/health')).json();
                    await deck.applyRevisions_(health);
                    return document.getElementById('talk-task-progress').textContent.includes('Tasks 7/7');
                })()"#,
                Duration::from_secs(10),
            )
            .await
            .expect("shared monitor observes completed tasks");
        let got = browser
            .eval(
                &page,
                "document.getElementById('talk-task-progress').textContent",
            )
            .await
            .expect("completed text");
        assert!(got.as_str().unwrap().contains("Tasks 7/7"), "{got}");
        assert!(
            got.as_str().unwrap().contains("Other unresolved matters"),
            "{got}"
        );
        // Both revisions in one event still fetch the detail only once.
        tasks[0].status = TaskStatus::Queued;
        queue.put(&mut tasks[0]).expect("requeue");
        talk::record(&mut chat, &talks, "Another topic", Vec::new()).expect("chat revision");
        let got = browser
            .eval(
                &page,
                r#"(async () => {
            const native = window.fetch;
            let details = 0;
            window.fetch = (...args) => {
                if (String(args[0]).endsWith('/api/talks/' + deck.state.talkDetail.id + '/core')) details++;
                return native(...args);
            };
            try {
                const deadline = performance.now() + 10000;
                do {
                    const health = await (await native('/api/health')).json();
                    if (health.queue_rev !== deck.state.rev.queue && health.talks_rev !== deck.state.rev.talks) {
                        await deck.applyRevisions_(health);
                        break;
                    }
                    await new Promise(resolve => setTimeout(resolve, 50));
                } while (performance.now() < deadline);
            } finally { window.fetch = native; }
            return { details, text: document.getElementById('talk-task-progress').textContent };
        })()"#,
            )
            .await
            .expect("requeue refresh");
        assert_eq!(got["details"], 1, "{got}");
        assert!(got["text"].as_str().unwrap().contains("Tasks 6/7"), "{got}");
        let got = browser.eval(&page, r#"(async () => {
            const native = window.fetch, id = deck.state.talkDetail.id;
            const snapshot = structuredClone(deck.state.talkDetail.talk);
            const sections = structuredClone(deck.state.talkDetail.sections);
            const pending = [];
            const next = async part => {
                const deadline = performance.now() + 10000;
                while (!pending.length && performance.now() < deadline) await new Promise(resolve => setTimeout(resolve, 0));
                if (!pending.length) throw new Error('Expected next conversation request');
                const request = pending.shift();
                if (request.path !== '/api/talks/' + id + '/' + part)
                    throw new Error('Unexpected conversation request: ' + request.path);
                return request.resolve;
            };
            const response = body => ({ ok: true, status: 200, headers: new Headers(), json: async () => body });
            const out = {};
            window.fetch = (url, init) => {
                const path = new URL(typeof url === 'string' ? url : url.url, location.href).pathname;
                if (path === '/api/talks/' + id + '/core' || path === '/api/talks/' + id + '/sections')
                    return new Promise(resolve => pending.push({path, resolve}));
                return native(url, init);
            };
            try {
                const old = deck.loadTalk(id), fresh = deck.loadTalk(id);
                out.coalesced = pending.length === 1;
                const health = await (await fetch('/api/health')).json();
                out.unrelatedRead = Object.hasOwn(health, 'talks_rev') && pending.length === 1;
                (await next('core'))(response(snapshot));
                (await next('sections'))(response(sections));
                await Promise.all([old, fresh]);
                // Retain a pending sections response, then supersede it with
                // an operation whose core response is also kept pending.
                const obsolete = deck.loadTalk(id);
                (await next('core'))(response(snapshot));
                const staleSections = await next('sections');
                deck.acceptTalkUpdate({ id, status: 'closed' });
                out.preserved = deck.state.talkDetail.talk.task_progress.total === 7
                    && deck.state.talkDetail.talk.tasks.length === 7;
                // A newer operation cancels the preceding core and enrichment.
                const stale = pending.splice(0);
                deck.acceptTalkUpdate({ id, status: 'open' });
                const latest = deck.loadTalk(id);
                (await next('core'))(response(snapshot));
                (await next('sections'))(response(sections));
                await latest;
                stale[0].resolve({ ok: false, status: 404, headers: new Headers(), text: async () => '{}' });
                staleSections(response({ ...sections, tasks: [], task_progress: { state: 'none', total: 0, done: 0, counts: {}, unfinished_ids: [] } }));
                await obsolete;
                await new Promise(resolve => setTimeout(resolve, 0));
                out.stale404Ignored = !deck.state.talkDetail.gone && !!deck.state.talkDetail.talk
                    && deck.state.talkDetail.talk.tasks.length === 7;
                deck.renderTalkTasks({ id });
                out.unknown = document.getElementById('talk-task-progress-text').textContent.includes('not loaded yet');
                deck.renderTalkTasks({ id, tasks: [], task_progress: { state: 'none', total: 0, done: 0, counts: {}, unfinished_ids: [] } });
                out.empty = document.getElementById('talk-task-progress-text').textContent === 'No linked tasks.'
                    && document.getElementById('talk-tasks-panel').hidden;
            } finally { window.fetch = native; }
            return out;
        })()"#).await.expect("operation and read races");
        for key in [
            "coalesced",
            "unrelatedRead",
            "preserved",
            "stale404Ignored",
            "unknown",
            "empty",
        ] {
            assert_eq!(got[key], true, "@{width} {key}: {got}");
        }
        browser.close_page(&page).await;
    }
}

/// Discussion-only chats use owner context, never execution-shaped prose.
/// Exercise the actual tail in both scroll hosts, not just a short header view.
#[tokio::test]
async fn chat_context_summary_follows_topic_and_stays_at_closed_tail() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP chat context summary: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let talks = Talks::at(home.join("talks"));
    let base = serve_with_client_probe(
        &home,
        Queue::at(home.join("queue")),
        talks.clone(),
        home.join("runs"),
        &fx.repo,
        ClientProbe::Goals,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.unwrap();
    for (width, height, mobile) in [(390, 844, true), (1280, 900, false)] {
        let mut chat = talk::begin(&talks, &fx.config, fx.repo.clone(), None).unwrap();
        for index in 0..240 {
            talk::record(
                &mut chat,
                &talks,
                &format!(
                    "Earlier question {index}\n\n{}",
                    "Discussion paragraph.\n\n".repeat(3)
                ),
                Vec::new(),
            )
            .unwrap();
        }
        let topic = "Compare the deployment choices without starting implementation. ".repeat(8);
        talk::record(&mut chat, &talks, &topic, Vec::new()).unwrap();
        let page = browser
            .open_page(&format!("{base}#/chat/{}", chat.id), width, height, mobile)
            .await
            .unwrap();
        browser.wait_for(&page, "!!window.deck && !!deck.state.talkDetail.sections && document.querySelectorAll('#talk-turns > li').length === 241",
            Duration::from_secs(30)).await.unwrap();
        let got = browser.eval(&page, r##"(async () => {
          const check = (ok, why) => { if (!ok) throw new Error(why); };
          const pane = document.getElementById('view-talk');
          const split = document.getElementById('main').dataset.split === '1';
          const move = top => split ? pane.scrollTo(0, top) : window.scrollTo(0, top);
          const position = () => split ? pane.scrollTop : scrollY;
          const frame = () => new Promise(requestAnimationFrame);
          const strip = document.getElementById('talk-task-progress');
          const details = document.getElementById('talk-summary-details');
          const purpose = deck.state.talkDetail.talk.display_context.purpose;
          check(purpose && document.getElementById('talk-goal-purpose').textContent === purpose, 'server-projected owner context');
          check(document.getElementById('talk-goal-state').textContent.includes('Discussion'), 'no goal is discussion, not working');
          check(document.getElementById('talk-goal-state').textContent.includes('Recent topic'), 'recent fallback is labelled');
          check(document.getElementById('talk-goal-open').hidden, 'context is not an execution link');
          check(!details.open, 'compact by default');
          const measure = () => {
            const sr = strip.getBoundingClientRect();
            const ir = document.getElementById('f-talk-say').getBoundingClientRect();
            const lr = document.getElementById('talk-turns').lastElementChild.getBoundingClientRect();
            const top = split ? pane.getBoundingClientRect().top : document.querySelector('.top').getBoundingClientRect().bottom;
            const dock = document.querySelector('.dock');
            const bottom = split ? pane.getBoundingClientRect().bottom : dock.getBoundingClientRect().top;
            check(sr.top >= top && sr.bottom <= ir.top, 'summary and input visible without overlap');
            check(ir.bottom <= bottom, 'input not covered by dock');
            check(lr.bottom > top && lr.bottom <= sr.top, 'last message visible above summary');
            check(strip.scrollWidth <= strip.clientWidth && sr.left >= 0 && sr.right <= innerWidth, 'summary fits pane');
          };
          await frame();
          await frame();
          measure();
          check(position() > 10000 && document.getElementById('talk-turns').scrollHeight > 50000, 'long chat initially opens at the tail');
          window.dispatchEvent(new WheelEvent('wheel'));
          move(split ? pane.scrollHeight : document.documentElement.scrollHeight);
          await frame();
          measure();
          details.querySelector('summary').click();
          await frame();
          check(details.open && document.getElementById('talk-summary-purpose').innerText === purpose, 'disclosure exposes full context text');
          details.querySelector('summary').click();
          // Exercise the real file-input/upload/preview path, not a painted thumbnail.
          const transfer = new DataTransfer();
          const png = Uint8Array.from(atob('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNQaDjwHwAEhAJgikCezQAAAABJRU5ErkJggg=='), c => c.charCodeAt(0));
          transfer.items.add(new File([png], 'context-preview.png', {type:'image/png'}));
          const files = document.getElementById('talk-file-input');
          files.files = transfer.files;
          files.dispatchEvent(new Event('change', {bubbles:true}));
          for (let n = 0; n < 100; n++) {
            const image = document.querySelector('#talk-say-thumbs img');
            if (image?.complete && image.naturalWidth && !document.querySelector('#talk-say-thumbs .is-uploading')) break;
            await new Promise(resolve => setTimeout(resolve, 20));
          }
          const preview = document.querySelector('#talk-say-thumbs img');
          check(preview?.naturalWidth > 0 && !document.querySelector('#talk-say-thumbs .is-failed'), 'uploaded attachment preview remains usable');
          move(split ? pane.scrollHeight : document.documentElement.scrollHeight);
          await frame();
          measure();
          document.querySelector('#talk-say-thumbs button').click();
          document.querySelector('#talk-turns > li:last-child .turn-actions button').click();
          await frame();
          check(!document.getElementById('talk-reply-preview').hidden, 'reply still works beside summary');
          document.querySelector('#talk-reply-preview button').click();
          const input = document.getElementById('f-talk-say');
          input.value = 'Unsent discussion draft';
          input.dispatchEvent(new Event('input', {bubbles:true}));
          check(document.getElementById('talk-close-go').disabled, 'draft guard retained');
          window.dispatchEvent(new WheelEvent('wheel'));
          move(500); await frame();
          window.summaryReadingPosition = position();
          const anchor = [...document.querySelectorAll('#talk-turns > li')].find(row => row.getBoundingClientRect().bottom > 200);
          window.summaryReadingAnchor = {id:anchor.id, top:anchor.getBoundingClientRect().top};
          return true;
        })()"##).await.unwrap();
        assert_eq!(got, true, "discussion at {width}px");
        talk::record(
            &mut chat,
            &talks,
            "New topic: compare accessibility tradeoffs instead.",
            Vec::new(),
        )
        .unwrap();
        browser
            .eval(&page, &format!("deck.loadTalk({:?})", chat.id))
            .await
            .unwrap();
        let got = browser.eval(&page, r##"(() => {
          const pane = document.getElementById('view-talk');
          const position = document.getElementById('main').dataset.split === '1' ? pane.scrollTop : scrollY;
          return {
            topic: document.getElementById('talk-goal-purpose').textContent.includes('accessibility tradeoffs'),
            // Preserve the visible message, allowing native anchoring when the
            // independently loaded global header changes its height.
            reading: position > 100 && Math.abs(document.getElementById(window.summaryReadingAnchor.id).getBoundingClientRect().top - window.summaryReadingAnchor.top) <= 1,
            before: window.summaryReadingPosition, after: position,
            anchor: window.summaryReadingAnchor, anchorAfter: document.getElementById(window.summaryReadingAnchor.id)?.getBoundingClientRect().top,
            draft: document.getElementById('f-talk-say').value === 'Unsent discussion draft'
          };
        })()"##).await.unwrap();
        for key in ["topic", "reading", "draft"] {
            assert_eq!(got[key], true, "{key} at {width}px: {got}");
        }
        if let Ok(dir) = std::env::var("MAGI_CHAT_SUMMARY_EVIDENCE") {
            browser.eval(&page, r##"(async () => {
              const pane = document.getElementById('view-talk');
              window.dispatchEvent(new WheelEvent('wheel'));
              if (document.getElementById('main').dataset.split === '1') pane.scrollTo(0, pane.scrollHeight);
              else window.scrollTo(0, document.documentElement.scrollHeight);
              await new Promise(requestAnimationFrame);
            })()"##).await.unwrap();
            std::fs::create_dir_all(&dir).unwrap();
            let shot = browser
                .call(
                    Some(&page.session),
                    "Page.captureScreenshot",
                    serde_json::json!({"format":"png", "captureBeyondViewport":false}),
                )
                .await
                .unwrap();
            std::fs::write(
                std::path::Path::new(&dir).join(format!("chat-context-tail-{width}.png.base64")),
                shot["data"].as_str().unwrap(),
            )
            .unwrap();
        }
        // A finished authorization predates the current owner topic. It is
        // retained as execution history, but must not replace the discussion.
        chat.goals = vec![
            serde_json::from_value(serde_json::json!({
                "id":"old-goal", "purpose":"Old finished work", "scope":"old",
                "condition":{"description":"Reviewed", "kind":"owner_review"},
                "state":"completed", "step":"Previously completed", "source_turn":0,
                "owner_input":"Earlier question 0", "tasks":[], "runs":[], "watches":[],
                "evidence":"{}", "wake":1, "handled":1, "started":null, "wakes":0,
                "last_checked":null, "fingerprint":""
            }))
            .unwrap(),
        ];
        chat.selected_goal = Some("old-goal".into());
        talks.put(&mut chat).unwrap();
        browser
            .eval(&page, &format!("deck.loadTalk({:?})", chat.id))
            .await
            .unwrap();
        assert_eq!(browser.eval(&page, "document.getElementById('talk-goal-purpose').textContent.includes('accessibility tradeoffs') && document.getElementById('talk-goal-state').textContent.includes('Discussion')").await.unwrap(), true);
        chat.goals[0].state = serde_json::from_value(serde_json::json!("stopped")).unwrap();
        chat.goals[0].rev += 1;
        talks.put(&mut chat).unwrap();
        talk::close(&mut chat, &talks).unwrap();
        browser
            .eval(&page, &format!("deck.loadTalk({:?})", chat.id))
            .await
            .unwrap();
        let got = browser.eval(&page, r##"(async () => {
          const pane = document.getElementById('view-talk');
          const split = document.getElementById('main').dataset.split === '1';
          window.dispatchEvent(new WheelEvent('wheel'));
          if (split) pane.scrollTo(0, pane.scrollHeight);
          else window.scrollTo(0, document.documentElement.scrollHeight);
          await new Promise(requestAnimationFrame);
          const strip = document.getElementById('talk-task-progress');
          const r = strip.getBoundingClientRect();
          return {
            summary: !strip.hidden && r.top >= 0 && r.bottom <= innerHeight,
            discussion: document.getElementById('talk-goal-state').textContent.includes('Stopped'),
            closed: document.getElementById('talk-say').hidden && !document.getElementById('talk-closed').hidden,
            draft: document.getElementById('f-talk-say').value === 'Unsent discussion draft',
            reopen: !document.getElementById('talk-reopen-go').hidden,
            transcript: document.getElementById('talk-turns').lastElementChild.getBoundingClientRect().bottom <= r.top
          };
        })()"##).await.unwrap();
        for key in [
            "summary",
            "discussion",
            "closed",
            "draft",
            "reopen",
            "transcript",
        ] {
            assert_eq!(got[key], true, "closed {key} at {width}px: {got}");
        }
        if let Ok(dir) = std::env::var("MAGI_CHAT_SUMMARY_EVIDENCE") {
            std::fs::create_dir_all(&dir).unwrap();
            let shot = browser
                .call(
                    Some(&page.session),
                    "Page.captureScreenshot",
                    serde_json::json!({"format":"png", "captureBeyondViewport":false}),
                )
                .await
                .unwrap();
            std::fs::write(
                std::path::Path::new(&dir)
                    .join(format!("chat-context-closed-tail-{width}.png.base64")),
                shot["data"].as_str().unwrap(),
            )
            .unwrap();
        }
        browser
            .eval(&page, "document.getElementById('talk-reopen-go').click()")
            .await
            .unwrap();
        browser.wait_for(&page, "!document.getElementById('talk-say').hidden && document.getElementById('talk-closed').hidden",
            Duration::from_secs(30)).await.unwrap();
        assert_eq!(browser.eval(&page, "document.getElementById('f-talk-say').value === 'Unsent discussion draft' && !document.getElementById('talk-task-progress').hidden").await.unwrap(), true);
        let got = browser.eval(&page, r##"(() => {
          const talk = deck.state.talkDetail.talk;
          deck.renderTalkTasks({...talk, goals:[], display_context:{purpose:'', state:'unavailable', owner_at:null}});
          const unavailable = !document.getElementById('talk-goal').hidden
            && document.getElementById('talk-goal-purpose').textContent.includes('unavailable')
            && document.getElementById('talk-goal-state').hidden
            && document.getElementById('talk-goal-open').hidden;
          deck.renderTalkTasks({...talk, goals:[], display_context:{purpose:'新しい話題', state:'unavailable', owner_at:null}});
          const excerpt = document.getElementById('talk-goal-purpose').textContent === '新しい話題'
            && !document.getElementById('talk-goal-state').hidden
            && document.getElementById('talk-goal-state').textContent === 'Discussion · Context unavailable';
          deck.renderTalkTasks({...talk, goals:[], display_context:{purpose:'', state:'empty', owner_at:null}});
          const empty = !document.getElementById('talk-goal').hidden
            && document.getElementById('talk-goal-purpose').textContent.includes('No conversation topic')
            && document.getElementById('talk-goal-state').hidden;
          deck.renderTalkTasks({...talk, goals:[], display_context:{purpose:'Saved compact topic', state:'current', owner_at:null}});
          const current = document.getElementById('talk-goal-state').textContent === 'Discussion'
            && document.getElementById('talk-summary-purpose').textContent === 'Saved compact topic';
          deck.renderTalkTasks(talk);
          return {unavailable, excerpt, empty, current};
        })()"##).await.unwrap();
        for key in ["unavailable", "excerpt", "empty", "current"] {
            assert_eq!(got[key], true, "{key} at {width}px: {got}");
        }
        browser.close_page(&page).await;
    }
}

// Durable goal summaries share the task-progress strip; links are resolved
// through owned records rather than model-authored text or guessed ids.
common::e2e! {
async fn durable_chat_goals_stay_compact_safe_and_navigable() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP durable chat goals: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let talks = Talks::at(home.join("talks"));
    let queue = Queue::at(home.join("queue"));
    let conversation = fx.tmp.path().join("conversation-home");
    std::fs::create_dir(&conversation).unwrap();
    let owner_input = "Follow the retry fix in the other repository and ask me to review the result.";
    let mut config = fx.config.clone();
    config.agents.truncate(1);
    let script = fx.tmp.path().join("goal-agent.sh");
    std::fs::write(&script, r#"#!/bin/sh
set -eu
cat >/dev/null
"$GOAL_MAGI" task control goal establish --id queued-goal \
  --repo "$GOAL_REPO" --task "$GOAL_TASK" --purpose "$GOAL_PURPOSE" \
  --scope "retry fix" --condition "Owner reviews the result" --completion owner-review
"$GOAL_MAGI" task control goal update queued-goal --step "Wait for a worker"
printf 'Registered the cross-repository goal.\n'
"#).unwrap();
    config.agents[0].command = vec!["sh".into(), script.display().to_string()];
    config.agents[0].env.extend(common::magi_cli_env(&home, "GOAL_MAGI"));
    let mut chat = talk::begin(&talks, &config, conversation.clone(), None).unwrap();
    for index in 0..240 {
        talk::record(
            &mut chat,
            &talks,
            &format!(
                "Earlier discussion {index}\n\n{}",
                "Transcript context.\n\n".repeat(3)
            ),
            Vec::new(),
        )
        .unwrap();
    }
    let mut task = Task::new(
        "Retry fix".into(),
        owner_input.into(),
        fx.repo.clone(),
        Source::Agent {
            run: chat.id.clone(),
            node: magi::queue::CHAT_NODE.into(),
        },
    );
    let mut run = RunState::new(
        fx.repo.clone(),
        "main".into(),
        "0000000".into(),
        owner_input.into(),
        fx.config.clone(),
    );
    run.status = RunStatus::Reviewing;
    run.reserve_under(&home).unwrap();
    let reserve_run = |repo| {
        let mut state = RunState::new(
            repo,
            "main".into(),
            "0000000".into(),
            owner_input.into(),
            fx.config.clone(),
        );
        state.reserve_under(&home).unwrap();
        state
    };
    let direct_run = reserve_run(fx.repo.clone());
    let foreign_run = reserve_run(chat.repo.clone());
    let corrupt_run = reserve_run(fx.repo.clone());
    let mismatched_run = reserve_run(fx.repo.clone());
    let run_file = |id: &str| home.join("runs").join(id).join("run.json");
    std::fs::write(run_file(&corrupt_run.id), b"not json").unwrap();
    // A readable record under the wrong reference must not produce a link.
    std::fs::write(
        run_file(&mismatched_run.id),
        serde_json::to_vec(&direct_run).unwrap(),
    )
    .unwrap();
    queue.put(&mut task).unwrap();
    // An owner can attach an existing same-repository task even when this
    // conversation did not file it. It must not inflate "filed from here".
    let mut execution = Task::new(
        "Existing review task".into(),
        owner_input.into(),
        fx.repo.clone(),
        Source::Human,
    );
    execution.runs.push(run.id.clone());
    queue.put(&mut execution).unwrap();
    let mut unrelated = Task::new(
        "Another chat's work".into(),
        "Not this goal".into(),
        fx.repo.join("other-repository"),
        Source::Agent {
            run: "another-chat".into(),
            node: magi::queue::CHAT_NODE.into(),
        },
    );
    unrelated.runs.push(run.id.clone());
    queue.put(&mut unrelated).unwrap();
    let purpose = "<img src=x onerror=alert(1)> Ship the retry fix without losing the conversation";
    config.agents[0].env.extend([
        ("GOAL_REPO".into(), fx.repo.display().to_string()),
        ("GOAL_TASK".into(), task.id.clone()),
        ("GOAL_PURPOSE".into(), purpose.into()),
    ]);
    std::fs::write(conversation.join("magi.toml"), toml::to_string(&config).unwrap()).unwrap();
    let base = serve_with_client_probe(
        &home, queue.clone(), talks.clone(), home.join("runs"), &fx.repo, ClientProbe::Goals,
    ).await;
    let mut browser = cdp::Browser::launch(&chrome).await.unwrap();
    let page = browser.open_page(&format!("{base}#/chat/{}", chat.id), 1280, 900, false).await.unwrap();
    browser.wait_for(&page, "!!window.deck && !!deck.state.talkDetail?.talk && document.getElementById('view-talk')?.hidden === false", Duration::from_secs(30)).await.unwrap();
    // Clearing the composer is synchronous admission, not turn completion.
    let submitted = browser.eval(&page, &format!(
        "(() => {{ const input = document.getElementById('f-talk-say'); input.value = {owner_input:?}; input.dispatchEvent(new Event('input', {{bubbles:true}})); document.getElementById('talk-send').click(); return input.value === ''; }})()"
    )).await.unwrap();
    assert_eq!(submitted, true, "goal registration send was not accepted by the composer");
    let page_result = browser.wait_for(&page,
        "document.getElementById('talk-turns')?.textContent.includes('Registered the cross-repository goal.')",
        Duration::from_secs(60)).await;
    chat = Talks::at(home.join("talks")).get(&chat.id).unwrap();
    if let Err(error) = page_result {
        let page_state = browser.eval(&page, r#"({
          error: document.getElementById('talk-error')?.textContent,
          pending: document.getElementById('talk-pending')?.textContent,
          thinking: deck.state.talkDetail?.talk?.thinking,
          waiting: deck.state.talkWaits.has(deck.state.talkDetail?.id)
        })"#).await;
        panic!(
            "goal registration failed: {error}; turns {:?}; pending {:?} ({} messages); page {page_state:?}",
            chat.turns.iter().map(|t| &t.body).collect::<Vec<_>>(),
            chat.pending,
            chat.pending_messages.len(),
        );
    }
    assert_eq!(chat.repo, conversation.canonicalize().unwrap());
    assert_eq!(chat.goals[0].repo, Some(fx.repo.canonicalize().unwrap()));
    assert_eq!(chat.goals[0].tasks, vec![task.id.clone()]);
    browser.close_page(&page).await;
    let seed_goal = |id: &str, state: &str, step: &str, tasks: Vec<String>, runs: Vec<String>| {
        serde_json::from_value::<magi::chat_goal::Goal>(serde_json::json!({
            "id": id, "purpose": purpose, "scope": "retry fix",
            "repo": fx.repo.canonicalize().unwrap(),
            "condition": {"description": "Owner reviews the result", "kind": "owner_review"},
            "state": state, "step": step, "source_turn": chat.turns.len() - 1, "owner_input": owner_input,
            "tasks": tasks, "runs": runs, "watches": [],
            "evidence": "Seeded durable goal", "wake": 1, "handled": 1,
            "started": null, "wakes": 0, "last_checked": null, "fingerprint": ""
        }))
        .unwrap()
    };
    chat.goals.extend([
        seed_goal(
            "run-goal",
            "waiting",
            "Follow the recorded review",
            vec![execution.id.clone()],
            vec![direct_run.id.clone()],
        ),
        seed_goal(
            "direct-run-goal",
            "waiting",
            "Follow the directly referenced Run",
            vec![],
            vec![direct_run.id.clone()],
        ),
        seed_goal(
            "owner-goal",
            "owner",
            "Review the result before closing",
            vec![
                unrelated.id.clone(),
                "../escape".into(),
                "missing-task".into(),
            ],
            vec![
                foreign_run.id.clone(),
                "../escape".into(),
                "missing-run".into(),
            ],
        ),
    ]);
    chat.selected_goal = Some("queued-goal".into());
    talks.put(&mut chat).unwrap();
    for (width, height, mobile) in [(1280, 900, false), (390, 844, true)] {
        chat.selected_goal = Some("queued-goal".into());
        chat.goals[1].state = serde_json::from_value(serde_json::json!("waiting")).unwrap();
        chat.goals[1].rev += 1;
        talks.put(&mut chat).unwrap();
        task.status = TaskStatus::Queued;
        queue.put(&mut task).unwrap();
        let page = browser
            .open_page(&format!("{base}?manual-goal-refresh#/chat/{}", chat.id), width, height, mobile)
            .await
            .unwrap();
        browser
            .wait_for(
                &page,
                "!!window.deck && !!deck.state.talkDetail.sections && !document.getElementById('talk-goal-open').hidden",
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        let got = browser.eval(&page, &format!(r##"(() => {{
          const check = (ok, why) => {{ if (!ok) throw new Error(why); }};
          const goal = document.getElementById('talk-goal');
          const strip = document.getElementById('talk-task-progress');
          const link = document.getElementById('talk-goal-open');
          check(goal.parentElement === strip && !goal.hidden, 'one integrated progress strip');
          check(document.getElementById('talk-goal-purpose').textContent === 'Goal: ' + {purpose:?}, 'literal purpose');
          check(!goal.querySelector('img'), 'goal text cannot create HTML');
          check(document.getElementById('talk-goal-state').textContent === 'Ready to continue', 'runnable is not proof of working');
          const step = document.getElementById('talk-goal-step');
          check(step.getBoundingClientRect().height === 0, 'step hidden while compact');
          check(step.title === {repo_path:?} && step.textContent.includes('Repo: '), 'target checkout, not chat directory');
          check(link.getAttribute('href') === '#/tasks/' + {task_id:?}, 'owned pre-run task link');
          check(!document.getElementById('talk-tasks-panel').open, 'task panel stays folded');
          check(strip.textContent.includes('Tasks 0/1'), 'task progress retained');
          check(strip.parentElement.id === 'talk-composer', 'summary travels with composer, not header');
          check(document.querySelectorAll('#talk-task-progress').length === 1, 'no duplicate header panel');
          check(document.getElementById('talk-goal-freshness').textContent.includes('Evidence not checked'), 'freshness visible while compact');
          const rect = strip.getBoundingClientRect();
          check(rect.height <= 72, `two-line summary (${{innerWidth}}px: ${{rect.height}}px)`);
          const details = document.getElementById('talk-summary-details');
          details.querySelector('summary').click();
          check(step.innerText.includes('Wait for a worker') && step.getBoundingClientRect().height > 0, 'expanded step visible');
          details.querySelector('summary').click();
          check(rect.left >= 0 && rect.right <= innerWidth && strip.scrollWidth <= strip.clientWidth, 'phone wrapping');
          const input = document.getElementById('f-talk-say');
          input.value = 'Keep this unsent draft';
          input.dispatchEvent(new Event('input', {{ bubbles: true }}));
          check(document.getElementById('talk-close-go').disabled, 'draft close guard');
          check(document.getElementById('talk-close-reason').textContent.includes('unsent'), 'guard explanation');
          return true;
        }})()"##, purpose = purpose, task_id = task.id, repo_path = fx.repo.canonicalize().unwrap().display().to_string())).await.unwrap();
        assert_eq!(got, true, "initial goal at {width}px");
        let tail = browser.eval(&page, r##"(async () => {
          await new Promise(requestAnimationFrame);
          const pane = document.getElementById('view-talk');
          const split = document.getElementById('main').dataset.split === '1';
          if ((split ? pane.scrollTop : scrollY) < 10000
              || document.getElementById('talk-turns').scrollHeight < 50000)
            throw new Error('long goal conversation did not initially open at the tail');
          const initialSummary = document.getElementById('talk-task-progress').getBoundingClientRect();
          const initialInput = document.getElementById('f-talk-say').getBoundingClientRect();
          const initialLast = document.getElementById('talk-turns').lastElementChild.getBoundingClientRect();
          if (initialLast.bottom > initialSummary.top || initialSummary.bottom > initialInput.top
              || initialInput.bottom > innerHeight) throw new Error('initial tail summary/input cover the last message');
          const summary = document.getElementById('talk-task-progress');
          const sr = summary.getBoundingClientRect();
          const input = document.getElementById('f-talk-say').getBoundingClientRect();
          const last = document.getElementById('talk-turns').lastElementChild.getBoundingClientRect();
          const top = split ? pane.getBoundingClientRect().top : document.querySelector('.top').getBoundingClientRect().bottom;
          const bottom = split ? pane.getBoundingClientRect().bottom : innerHeight;
          if (last.top < top) throw new Error('latest message text is hidden behind the header');
          return {split, summary: sr.top >= top && sr.bottom <= input.top,
            input: input.top >= top && input.bottom <= bottom,
            transcript: last.bottom > top && last.bottom <= sr.top,
            hit: summary.contains(document.elementFromPoint(sr.left + sr.width / 2, sr.top + sr.height / 2))};
        })()"##).await.unwrap();
        for key in ["summary", "input", "transcript", "hit"] {
            assert_eq!(tail[key], true, "tail {key} at {width}px: {tail}");
        }
        assert_eq!(tail["split"], !mobile, "desktop exercises split pane");
        if let Ok(dir) = std::env::var("MAGI_CHAT_SUMMARY_EVIDENCE") {
            std::fs::create_dir_all(&dir).unwrap();
            let shot = browser
                .call(
                    Some(&page.session),
                    "Page.captureScreenshot",
                    serde_json::json!({"format":"png", "captureBeyondViewport":false}),
                )
                .await
                .unwrap();
            std::fs::write(
                std::path::Path::new(&dir).join(format!("chat-goal-tail-{width}.png.base64")),
                shot["data"].as_str().unwrap(),
            )
            .unwrap();
        }
        // An unrelated automatic watch notice must not replace the selected goal.
        let watch = magi::prompt::chat_watch_notice(
            "unrelated-watch",
            "exit status 0",
            "Unrelated background observation",
        );
        talk::queue_once(&mut chat, &talks, &watch, &format!("summary-watch-{width}")).unwrap();
        talk::drain(&mut chat, &talks).unwrap();
        browser
            .eval(
                &page,
                &format!("deck.loadTalk({:?}, {{background:true}})", chat.id),
            )
            .await
            .unwrap();
        assert_eq!(
            browser
                .eval(
                    &page,
                    &format!(
                        "document.getElementById('talk-goal-purpose').textContent === {:?}",
                        format!("Goal: {purpose}")
                    )
                )
                .await
                .unwrap(),
            true
        );
        // A refresh can join an in-flight core/sections read. The link is
        // deliberately absent until both snapshots agree; click only the
        // actual, freshly bound task link, in the same browser evaluation.
        browser
            .wait_for(
                &page,
                &format!(
                    r##"(() => {{
                  const talk = deck.state.talkDetail.talk;
                  const link = document.getElementById('talk-goal-open');
                  if (!talk || talk.goal_link_for !== talk.updated_at || link.hidden
                      || link.getAttribute('href') !== {href:?}) return false;
                  link.click();
                  return true;
                }})()"##,
                    href = format!("#/tasks/{}", task.id)
                ),
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        browser
            .wait_for(
                &page,
                "deck.state.route.name === 'task' && !document.getElementById('view-task').hidden",
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        // Intercept before returning to Chat so the route's first sections
        // read is held even if another refresh joins it.
        browser.eval(&page, &format!(r#"(() => {{
          const native = window.fetch;
          const suffix = '/api/talks/' + {id:?} + '/sections';
          const reads = window.goalReads = [];
          window.fetch = async (...args) => {{
            const response = await native(...args);
            if (String(args[0]) === suffix && response.ok) {{
              const {{goal_link_for, goal_link}} = await response.clone().json();
              const talk = deck.state.talkDetail.talk;
              const link = document.getElementById('talk-goal-open');
              const read = {{version: goal_link_for, target: goal_link,
                pending: talk?.selected_goal === 'run-goal' && talk.updated_at === goal_link_for
                  && link.hidden && !link.hasAttribute('href')}};
              reads.push(read);
              if (reads.length === 1) {{
                window.oldGoalSections = [...deck.detailSections.values()]
                  .find(job => job.controller.signal === args[1].signal).promise;
                await new Promise(resolve => window.releaseOldGoalSections = resolve);
              }}
            }}
            return response;
          }};
          window.restoreGoalFetch = () => window.fetch = native;
          history.back();
        }})()"#, id = chat.id)).await.unwrap();
        browser.wait_for(&page, "!!window.releaseOldGoalSections", Duration::from_secs(30)).await
            .unwrap_or_else(|error| panic!("hold previous sections at {width}px: {error}"));
        chat.selected_goal = Some("run-goal".into());
        talks.put(&mut chat).unwrap();
        let version = chat.updated_at.to_string();
        let run_href = format!("#/runs/{}", run.id);
        browser.eval(&page, &format!("void (window.newGoalRefresh = deck.loadTalk({:?}))", chat.id)).await.unwrap();
        let applied = browser.wait_for(
            &page,
            &format!(r#"(() => {{
              const talk = deck.state.talkDetail.talk;
              if (talk?.selected_goal !== 'run-goal' || talk.updated_at !== {version:?}
                  || talk.goal_link_for !== talk.updated_at) return false;
              const link = document.getElementById('talk-goal-open');
              if (link.hidden || link.getAttribute('href') !== {run_href:?})
                throw new Error(`Matching sections rendered the wrong link: ${{link.getAttribute('href')}}`);
              return true;
            }})()"#),
            Duration::from_secs(30),
        ).await;
        let before_release = browser.eval(&page, r#"(() => {
          const {selected_goal, updated_at, goal_link_for} = deck.state.talkDetail.talk;
          return {selected_goal, updated_at, goal_link_for, reads: window.goalReads,
            href: document.getElementById('talk-goal-open').getAttribute('href')};
        })()"#).await.unwrap();
        browser.eval(&page, r#"(async () => {
          window.releaseOldGoalSections();
          await Promise.all([window.oldGoalSections, window.newGoalRefresh]);
          window.restoreGoalFetch();
        })()"#).await.unwrap();
        applied.unwrap_or_else(|error| panic!("matching sections at {width}px: {error}; {before_release}"));
        assert_eq!(before_release["reads"][0]["target"]["goal"], "queued-goal");
        assert!(before_release["reads"].as_array().unwrap().iter().any(|read|
            read["version"] == version && read["target"]["goal"] == "run-goal" && read["pending"] == true
        ), "new core exposed a link before its sections at {width}px: {before_release}");
        let got = browser
            .eval(
                &page,
                &format!(
                    r##"(() => {{
          const link = document.getElementById('talk-goal-open');
          const out = {{
            waiting: document.getElementById('talk-goal-state').textContent === 'Waiting',
            run: !link.hidden && link.getAttribute('href') === {run_href:?},
            draft: document.getElementById('f-talk-say').value === 'Keep this unsent draft',
            folded: !document.getElementById('talk-tasks-panel').open,
            guarded: document.getElementById('talk-close-go').disabled,
          }};
          const talk = deck.state.talkDetail.talk;
          deck.renderTalkTasks({{...talk, updated_at: 'newer-core'}});
          out.staleHidden = link.hidden && !link.hasAttribute('href');
          out.invalidHidden = ['..', '../escape', 'a/b', 'a\\b', ''].every(id => {{
            deck.renderTalkTasks({{...talk, goal_link:{{...talk.goal_link, id}}}});
            return link.hidden && !link.hasAttribute('href');
          }});
          deck.renderTalkTasks({{...talk, goals:talk.goals.map(goal => goal.id === talk.selected_goal
            ? {{...goal, last_checked:'2000-01-01T00:00:00Z', evidence:JSON.stringify({{tasks:[{{evidence:{{unavailable:true}}}}]}})}}
            : goal)}});
          const freshness = document.getElementById('talk-goal-freshness').textContent;
          out.freshness = freshness.includes('Evidence may be stale') && freshness.includes('Evidence unavailable')
            && !document.getElementById('talk-summary-details').open;
          const runnable = talk.goals.map(goal => goal.id === talk.selected_goal
            ? {{...goal, state:'runnable', started:null}} : goal);
          deck.renderTalkTasks({{...talk, thinking:true, goals:runnable}});
          out.eligible = document.getElementById('talk-goal-state').textContent === 'Ready to continue';
          const started = runnable.map(goal => ({{...goal, started:goal.wake}}));
          deck.renderTalkTasks({{...talk, thinking:true, goals:started}});
          out.working = document.getElementById('talk-goal-state').textContent === 'Working';
          deck.renderTalkTasks({{...talk, thinking:false, goals:started}});
          out.settled = document.getElementById('talk-goal-state').textContent === 'Ready to continue';
          deck.renderTalkTasks(talk);
          link.click();
          return out;
        }})()"##
                ),
            )
            .await
            .unwrap();
        for key in [
            "waiting",
            "run",
            "draft",
            "folded",
            "guarded",
            "staleHidden",
            "invalidHidden",
            "freshness",
            "eligible",
            "working",
            "settled",
        ] {
            assert_eq!(got[key], true, "{key} at {width}px: {got}");
        }
        browser
            .wait_for(
                &page,
                &format!(
                    "deck.state.route.name === 'run' && deck.state.route.id === {:?} && !document.getElementById('view-run').hidden",
                    run.id
                ),
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        browser.eval(&page, "history.back()").await.unwrap();
        browser
            .wait_for(
                &page,
                "deck.state.route.name === 'talk' && !!deck.state.talkDetail.sections",
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        assert_eq!(
            browser
                .eval(&page, "document.getElementById('f-talk-say').value")
                .await
                .unwrap(),
            "Keep this unsent draft"
        );

        // Let the first sections response match the core, then save a newer
        // selection before the coalesced trailing request reaches the server.
        browser.eval(&page, &format!(r#"(() => {{
          const native = window.fetch;
          const suffix = '/api/talks/' + {id:?} + '/sections';
          let reads = 0;
          window.fetch = async (...args) => {{
            const talk = deck.state.talkDetail.talk;
            if (String(args[0]) !== suffix || talk?.selected_goal !== 'queued-goal') return native(...args);
            const core = talk.updated_at;
            if (++reads === 1) {{
              const response = await native(...args);
              window.firstGoalSections = await response.clone().json();
              window.firstGoalJob = [...deck.detailSections.values()]
                .find(job => job.controller.signal === args[1].signal);
              await new Promise(resolve => window.releaseFirstGoalSections = resolve);
              return response;
            }}
            await new Promise(resolve => window.sendGoalSections = resolve);
            const response = await native(...args);
            const {{goal_link_for: sections, goal_link}} = await response.clone().json();
            window.splitGoalRead = {{core, sections, goal: goal_link?.goal}};
            return response;
          }};
          window.restoreGoalFetch = () => window.fetch = native;
        }})()"#, id = chat.id)).await.unwrap();
        chat.selected_goal = Some("queued-goal".into());
        talks.put(&mut chat).unwrap();
        let old_version = chat.updated_at.to_string();
        let refresh = format!("deck.loadTalk({:?}, {{ background: true }})", chat.id);
        browser.eval(&page, &format!("void (window.firstGoalRefresh = {refresh})")).await.unwrap();
        browser.wait_for(&page, "!!window.releaseFirstGoalSections", Duration::from_secs(30)).await
            .unwrap_or_else(|error| panic!("hold matching sections response at {width}px: {error}"));
        browser.eval(&page, &format!("void (window.trailingGoalRefresh = {refresh})")).await.unwrap();
        browser.wait_for(&page, "!!window.firstGoalJob.refresh", Duration::from_secs(30)).await
            .unwrap_or_else(|error| panic!("join matching sections request at {width}px: {error}"));
        browser.eval(&page, "window.releaseFirstGoalSections()").await.unwrap();
        browser.wait_for(&page, "!!window.sendGoalSections", Duration::from_secs(30)).await
            .unwrap_or_else(|error| panic!("hold trailing sections request at {width}px: {error}"));
        chat.selected_goal = Some("direct-run-goal".into());
        talks.put(&mut chat).unwrap();
        let new_version = chat.updated_at.to_string();
        let recovered = browser.eval(&page, r#"(async () => {
          window.sendGoalSections();
          try {
            await Promise.all([window.firstGoalRefresh, window.trailingGoalRefresh]);
            const talk = deck.state.talkDetail.talk;
            const link = document.getElementById('talk-goal-open');
            return {first: window.firstGoalSections.goal_link_for,
              split: window.splitGoalRead, core: talk.updated_at, selection: talk.selected_goal,
              linked: talk.goal_link_for, href: link.hidden ? null : link.getAttribute('href')};
          } finally {
            window.restoreGoalFetch();
          }
        })()"#).await.unwrap();
        assert_eq!(recovered, serde_json::json!({
            "first": old_version,
            "split": {"core": old_version, "sections": new_version, "goal": "direct-run-goal"},
            "core": new_version, "selection": "direct-run-goal",
            "linked": new_version, "href": format!("#/runs/{}", direct_run.id)
        }), "recover split trailing sections read at {width}px");
        eprintln!("Recovered split goal reads at {width}px: {recovered}");

        // Only persisted references resolve links. Exercise each unsafe record
        // alone, then after an earlier valid direct reference.
        chat.selected_goal = Some("direct-run-goal".into());
        let invalid_runs = [
            "../escape".to_string(),
            "missing-run".to_string(),
            foreign_run.id.clone(),
            corrupt_run.id.clone(),
            mismatched_run.id.clone(),
        ];
        let mut cases = vec![
            (vec![direct_run.id.clone()], Some(&direct_run.id)),
            (
                vec![run.id.clone(), direct_run.id.clone()],
                Some(&direct_run.id),
            ),
        ];
        for invalid in invalid_runs {
            cases.push((vec![invalid.clone()], None));
            cases.push((vec![direct_run.id.clone(), invalid], Some(&direct_run.id)));
        }
        for (references, expected) in cases {
            chat.goals[2].runs = references;
            chat.goals[2].rev += 1;
            talks.put(&mut chat).unwrap();
            browser
                .eval(&page, &format!("deck.loadTalk({:?})", chat.id))
                .await
                .unwrap();
            let version = chat.updated_at.to_string();
            let expected =
                serde_json::to_string(&expected.map(|id| format!("#/runs/{id}"))).unwrap();
            browser
                .wait_for(
                    &page,
                    &format!(
                        r#"(() => {{
                          const {{talk, sections}} = deck.state.talkDetail;
                          if (talk?.updated_at !== {version:?} || talk.goal_link_for !== talk.updated_at) return false;
                          const link = document.getElementById('talk-goal-open');
                          const expected = {expected};
                          const {{hidden}} = link;
                          const href = link.getAttribute('href');
                          if (expected === null ? !hidden || href !== null : hidden || href !== expected) {{
                            throw new Error(JSON.stringify({{expected, hidden, href, updated_at: talk.updated_at,
                              goal_link_for: talk.goal_link_for, goal_link: talk.goal_link,
                              sections: {{goal_link_for: sections?.goal_link_for, goal_link: sections?.goal_link}}}}));
                          }}
                          return true;
                        }})()"#
                    ),
                    Duration::from_secs(30),
                )
                .await
                .unwrap_or_else(|error| {
                    panic!("direct Run references at {width}px: {error}; runs: {:?}", chat.goals[2].runs)
                });
        }
        browser
            .eval(&page, "document.getElementById('talk-goal-open').click()")
            .await
            .unwrap();
        browser
            .wait_for(
                &page,
                &format!(
                    "deck.state.route.name === 'run' && deck.state.route.id === {:?} && !document.getElementById('view-run').hidden",
                    direct_run.id
                ),
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        browser.eval(&page, "history.back()").await.unwrap();
        browser
            .wait_for(
                &page,
                "deck.state.route.name === 'talk' && !!deck.state.talkDetail.sections",
                Duration::from_secs(30),
            )
            .await
            .unwrap();

        // All filed tasks finishing is not completion of the selected goal.
        // An invalid selected id falls back to the latest durable goal.
        task.status = TaskStatus::Done;
        queue.put(&mut task).unwrap();
        chat.selected_goal = Some("removed-goal".into());
        talks.put(&mut chat).unwrap();
        browser
            .eval(&page, &format!("deck.loadTalk({:?})", chat.id))
            .await
            .unwrap();
        browser
            .wait_for(
                &page,
                "document.getElementById('talk-task-progress-text').textContent.includes('Tasks 1/1')",
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        let got = browser.eval(&page, r##"(() => {
          const link = document.getElementById('talk-goal-open');
          return {
            owner: document.getElementById('talk-goal-state').textContent === 'Needs your input',
            step: document.getElementById('talk-goal-step').textContent.includes('Review the result'),
            safe: link.hidden && !link.hasAttribute('href'),
            completeTasks: document.getElementById('talk-task-progress-text').textContent.includes('Tasks 1/1'),
            reviewNote: !document.getElementById('talk-task-progress-note').hidden,
            draft: document.getElementById('f-talk-say').value === 'Keep this unsent draft'
          };
        })()"##).await.unwrap();
        for key in [
            "owner",
            "step",
            "safe",
            "completeTasks",
            "reviewNote",
            "draft",
        ] {
            assert_eq!(got[key], true, "{key} at {width}px: {got}");
        }
        browser.close_page(&page).await;

        // A fresh browser consumer sees the persisted completed selection.
        chat.selected_goal = Some("run-goal".into());
        chat.goals[1].state = serde_json::from_value(serde_json::json!("completed")).unwrap();
        chat.goals[1].step = "Owner reviewed the result".into();
        // Fixture transitions must advance the revision, like guarded goal
        // updates; equal-revision whole-talk saves preserve the disk state.
        chat.goals[1].rev += 1;
        talks.put(&mut chat).unwrap();
        let page = browser
            .open_page(&format!("{base}#/chat/{}", chat.id), width, height, mobile)
            .await
            .unwrap();
        browser.wait_for(&page, "!!window.deck && !!deck.state.talkDetail.sections && document.getElementById('talk-goal-state').textContent === 'Completed'", Duration::from_secs(30)).await.unwrap();
        assert_eq!(
            browser.eval(&page, "deck.state.talkDetail.talk.goals.length === 4 && document.getElementById('talk-goal-step').textContent.includes('Owner reviewed')").await.unwrap(),
            true
        );
        browser.close_page(&page).await;
    }
}
}

#[tokio::test]
async fn run_refresh_keeps_question_focus_and_blocks_stale_actions() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP run refresh focus: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let mut run = RunState::new(
        fx.repo.clone(),
        "main".into(),
        "0000000".into(),
        "Check focus".into(),
        fx.config.clone(),
    );
    run.save_under(&home).unwrap();
    let questions = magi::ask::Questions::at(home.join("questions"));
    let mut q = magi::ask::Question::new(
        run.id.clone(),
        "review".into(),
        "seat".into(),
        "Keep typing".into(),
        "Details".into(),
        vec![],
    );
    questions.put(&mut q).unwrap();
    let base = serve_with_client_probe(
        &home,
        Queue::at(home.join("queue")),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
        ClientProbe::Run,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    for width in [390, 1280] {
        let page = browser
            .open_page(&format!("{base}#/runs/{}", run.id), width, 900, false)
            .await
            .unwrap();
        browser.wait_for(&page,
            "window.deck && deck.state.detail.evidenceError === false && !!document.querySelector('#run-asks textarea')",
            Duration::from_secs(30)).await.unwrap();
        let out = browser.eval(&page, r#"(async () => {
          // Finish boot's reads before establishing this refresh's baseline.
          await deck.loadRun(deck.state.detail.id, {background: true});
          const box = document.querySelector('#run-asks textarea');
          const panel = document.querySelector('#run-ask-panel');
          box.value = 'An unfinished answer'; box.focus(); box.setSelectionRange(3, 8);
          const originalFetch = window.fetch;
          const tabs = document.querySelector('.run-tabs');
          const meta = document.querySelector('#run-meta');
          // Measure the space where refresh notices are inserted. Adding
          // scrollY to a viewport coordinate can lose precision after focus
          // scrolls the page, and also includes unrelated chrome above meta.
          const top = () => tabs.getBoundingClientRect().top - meta.getBoundingClientRect().top;
          const before = top();
          // The relative measurement must still detect an inserted notice.
          const probe = document.createElement('div');
          probe.style.height = '10px';
          meta.after(probe);
          const detectsShift = top() !== before;
          probe.remove();
          const layoutSensitive = detectsShift && top() === before;
          const visible = tabs.getClientRects().length > 0 && tabs.getBoundingClientRect().height > 0;
          let releasePrevious, releaseCore, releaseEvidence, markTrailingStarted;
          const previousBarrier = new Promise(r => releasePrevious = r);
          const coreBarrier = new Promise(r => releaseCore = r);
          const evidenceBarrier = new Promise(r => releaseEvidence = r);
          const trailingStarted = new Promise(r => markTrailingStarted = r);
          const reads = {core: 0, evidence: 0};
          const trailing = new Set();
          let fail = false;
          window.fetch = async (...args) => {
            const url = String(args[0]);
            if (url.match(/\/api\/runs\/[^/]+(?:\/core)?$/)) {
              const section = url.endsWith('/core') ? 'core' : 'evidence';
              if (++reads[section] === 1) {
                await previousBarrier;
              } else {
                trailing.add(section);
                if (trailing.size === 2) markTrailingStarted();
                await (section === 'core' ? coreBarrier : evidenceBarrier);
              }
              if (fail) throw new Error('deliberate failure');
            }
            return originalFetch(...args);
          };
          const previous = deck.loadRun(deck.state.detail.id, {background: true});
          const refresh = deck.loadRun(deck.state.detail.id, {background: true});
          // An ordinary duplicate must join without superseding this refresh.
          const joined = deck.loadRun(deck.state.detail.id);
          const notice = document.querySelector('#run-evidence-state');
          const pendingLayout = visible && top() === before && (!notice || notice.hidden)
            && document.querySelector('#run-meta').getAttribute('aria-busy') === 'true';
          const button = [...document.querySelectorAll('#run-asks button')].find(b => b.textContent === 'Send answer');
          let clicked = 0;
          button.addEventListener('click', () => clicked++);
          button.click();
          const pending = document.activeElement === box && !panel.hidden
            && box.value === 'An unfinished answer' && clicked === 0
            && button.getAttribute('aria-disabled') === 'true';
          releasePrevious();
          // Both trailing fetches start only after the old callbacks finish.
          await trailingStarted;
          button.click();
          const stale = deck.state.detail.core === null && deck.state.detail.evidence === null
            && deck.state.detail.evidencePending === true && clicked === 0
            && document.querySelector('#run-meta').getAttribute('aria-busy') === 'true'
            && top() === before;
          releaseCore();
          while (!deck.state.detail.core) await new Promise(requestAnimationFrame);
          const coreLayout = top() === before
            && document.querySelector('#run-meta').getAttribute('aria-busy') === 'true';
          releaseEvidence(); await Promise.all([previous, refresh, joined]);
          const completedLayout = top() === before
            && !document.querySelector('#run-meta').hasAttribute('aria-busy');
          const success = document.activeElement === box && box.selectionStart === 3 && box.selectionEnd === 8;
          // A failed secondary refresh must leave the same editable DOM present.
          fail = true;
          await deck.loadRun(deck.state.detail.id, {background: true});
          button.click();
          const failure = document.activeElement === box && !panel.hidden
            && box.value === 'An unfinished answer' && clicked === 0;
          const error = document.querySelector('#run-evidence-state');
          const retry = !error.hidden && error.textContent.includes('deliberate failure')
            && !!error.querySelector('button');
          window.fetch = originalFetch;
          return {pending, stale, success, failure, pendingLayout, coreLayout, completedLayout, retry, layoutSensitive};
        })()"#).await.unwrap();
        assert_eq!(
            out,
            serde_json::json!({
                "pending": true,
                "stale": true,
                "success": true,
                "failure": true,
                "pendingLayout": true,
                "coreLayout": true,
                "completedLayout": true,
                "retry": true,
                "layoutSensitive": true,
            })
        );
        browser.close_page(&page).await;
    }
}

/// A background refresh of a displayed run must not insert a "Loading ..."
/// line under the run meta: everything below it would jump down and back up.
#[tokio::test]
async fn run_background_refresh_does_not_shift_content_below_notices() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP run refresh layout: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let mut run = RunState::new(
        fx.repo.clone(),
        "main".into(),
        "0000000".into(),
        "Check layout".into(),
        fx.config.clone(),
    );
    run.save_under(&home).unwrap();
    let base = serve_with_client_probe(
        &home,
        Queue::at(home.join("queue")),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
        ClientProbe::Run,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    for (w, h, mobile) in [(1280, 900, false), (390, 844, true)] {
        let page = browser
            .open_page(&format!("{base}#/runs/{}", run.id), w, h, mobile)
            .await
            .unwrap();
        browser
            .wait_for(
                &page,
                "window.deck && deck.state.detail.evidenceError === false",
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        let out = browser
            .eval(
                &page,
                r#"(async () => {
      const below = () => {
        // Measured from the notice anchor: only what the notices insert
        // between the two may move, not unrelated page chrome above them.
        const el = document.getElementById('run-tabs');
        const r = el.getBoundingClientRect();
        const m = document.getElementById('run-meta').getBoundingClientRect();
        return { top: r.top - m.top, visible: r.height > 0 && m.height > 0 };
      };
      const notice = () => ['run-core-state', 'run-evidence-state'].some(id => {
        const n = document.getElementById(id);
        return n && !n.hidden && n.getBoundingClientRect().height > 0;
      });
      // Settle once so the baseline is the steady layout, not first paint.
      await deck.loadRun(deck.state.detail.id, {background: true});
      const before = below();
      const originalFetch = window.fetch;
      let releaseCore, releaseAll;
      const coreGate = new Promise(r => releaseCore = r);
      const allGate = new Promise(r => releaseAll = r);
      window.fetch = async (...args) => {
        const url = String(args[0]);
        if (/\/api\/runs\/[^/]+\/core$/.test(url)) await coreGate;
        else if (/\/api\/runs\/[^/]+$/.test(url)) await allGate;
        return originalFetch(...args);
      };
      const refresh = deck.loadRun(deck.state.detail.id, {background: true});
      const pending = below();
      const pendingNotice = notice();
      const busy = document.getElementById('run-meta').getAttribute('aria-busy');
      releaseCore();
      await new Promise(r => setTimeout(r, 100));
      const coreOnly = below();
      releaseAll(); await refresh;
      const after = below();
      window.fetch = originalFetch;
      return {
        visible: [before, pending, coreOnly, after].every(p => p.visible),
        same: [pending, coreOnly, after].every(p => Math.abs(p.top - before.top) < 0.5),
        pendingNotice, busy,
        busyCleared: document.getElementById('run-meta').getAttribute('aria-busy'),
      };
    })()"#,
            )
            .await
            .unwrap();
        assert_eq!(
            out,
            serde_json::json!({
                "visible": true,
                "same": true,
                "pendingNotice": false,
                "busy": "true",
                "busyCleared": null,
            }),
            "at {w}px"
        );
        browser.close_page(&page).await;
    }
}

/// The evidence-ready transition must render the sections gated on it even
/// when the evidence payload equals what core already put on screen.
#[tokio::test]
async fn run_landing_renders_when_core_precedes_identical_evidence() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP run core-before-evidence: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let mut merged = RunState::new(
        fx.repo.clone(),
        "main".into(),
        "0000000".into(),
        "Merged run with identical core and evidence payloads".into(),
        fx.config.clone(),
    );
    merged.id = "20260901-000009-cc09".into();
    merged.status = RunStatus::Merged;
    // Core always reports unknown liveness; a record without the first-claim
    // marker (legacy) keeps the evidence payload equally unknown.
    merged.driver_claimed = None;
    merged.pr = Some(magi::run::PrRecord {
        url: "https://github.com/example/repo/pull/7".into(),
        number: 7,
        state: "merged".into(),
        checks: "green".into(),
        round: 0,
        rounds: 3,
        red_at_merge: Vec::new(),
    });
    merged.save_under(&home).unwrap();
    let base = serve_with_client_probe(
        &home,
        Queue::at(home.join("queue")),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
        ClientProbe::Run,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    let page = browser.open_page(&base, 1280, 900, false).await.unwrap();
    browser
        .wait_for(&page, "!!window.deck", Duration::from_secs(30))
        .await
        .unwrap();
    let out = browser.eval(&page, r#"(async () => {
      const originalFetch = window.fetch;
      let markCoreReady;
      const coreReady = new Promise(r => markCoreReady = r);
      let releaseEvidence;
      const evidenceBarrier = new Promise(r => releaseEvidence = r);
      window.fetch = async (...args) => {
        const url = String(args[0]);
        if (url.endsWith('/api/runs/20260901-000009-cc09/core')) {
          const res = await originalFetch(...args);
          const body = await res.json();
          return {
            ok: res.ok,
            status: res.status,
            headers: res.headers,
            json: () => {
              Promise.resolve().then(() => Promise.resolve()).then(markCoreReady);
              return Promise.resolve(body);
            },
          };
        }
        if (url.endsWith('/api/runs/20260901-000009-cc09')) {
          await evidenceBarrier;
        }
        return originalFetch(...args);
      };
      const loadMerged = deck.loadRun('20260901-000009-cc09');
      await coreReady;
      const coreBeforeEvidence = deck.state.detail.core !== null
        && deck.state.detail.evidence === null
        && deck.state.detail.evidenceError === true
        && !document.querySelector('#run-land .land-top');
      releaseEvidence();
      await loadMerged;
      const identicalPayloads = JSON.stringify(deck.state.detail.core) === JSON.stringify(deck.state.detail.evidence);
      const landRendered = deck.state.detail.evidenceError === false
        && !!document.querySelector('#run-land .land-top');
      window.fetch = originalFetch;
      return {coreBeforeEvidence, identicalPayloads, landRendered};
    })()"#).await.unwrap();
    assert_eq!(
        out,
        serde_json::json!({
            "coreBeforeEvidence": true,
            "identicalPayloads": true,
            "landRendered": true,
        })
    );
    browser.close_page(&page).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn run_detail_pulse_tabs_and_content_share_one_column() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP run layout: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let mut run = RunState::new(
        fx.repo.clone(),
        "main".into(),
        "0000000".into(),
        "Check the run detail layout".into(),
        fx.config.clone(),
    );
    run.status = RunStatus::Implementing;
    run.prep_complete = Some(true);
    run.driver_pid = Some(std::process::id());
    run.driver_started_at = magi::proc::process_started_at(std::process::id());
    run.seat_started("implement", "implement-A", Duration::from_secs(600), 0);
    run.event("implement", "Implementation dispatched");
    run.save_under(&home).unwrap();
    let base = serve_with_client_probe(
        &home,
        Queue::at(home.join("queue")),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
        ClientProbe::Run,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    for (width, height) in [
        (320, 740),
        (390, 844),
        (1079, 900),
        (1100, 900),
        (1280, 900),
        (1531, 1518),
    ] {
        let page = browser
            .open_page(
                &format!("{base}#/runs/{}", run.id),
                width,
                height,
                width <= 390,
            )
            .await
            .unwrap();
        // Evidence can arrive before SSE opens. Measure the pulse only after
        // its connection label has settled, so a reconnect-to-open update is
        // not mistaken for a layout shift caused by switching tabs.
        browser.wait_for(&page, "window.deck && deck.state.detail.evidenceError === false && !document.getElementById('run-progress').hidden && deck.state.streamOpen && document.getElementById('progress-connection').textContent === 'Stream connected'", Duration::from_secs(30)).await.unwrap();
        let out = browser.eval(&page, r#"(() => {
          const r = id => document.getElementById(id).getBoundingClientRect();
          const pulse = r('run-progress'), tabs = r('run-tabs'), active = r('run-active-panel'), pipe = r('progress-pipeline');
          const view = document.getElementById('view-run');
          return {
            stacked: pulse.bottom <= tabs.top + 1 && tabs.bottom <= active.top + 1,
            sameColumn: Math.abs(pulse.left - tabs.left) < 2 && Math.abs(pulse.width - tabs.width) < 2,
            fills: pulse.width > view.getBoundingClientRect().width * 0.6,
            runningNowVisible: !document.getElementById('run-active-panel').hidden && active.height > 0 && active.top < tabs.bottom + 50,
            correctMode: document.getElementById('main').hasAttribute('data-split') === (innerWidth >= 1080),
            folded: !document.getElementById('progress-pipeline').open,
            pipelineAfterActive: pipe.top >= active.bottom - 1,
            noOverflow: document.documentElement.scrollWidth <= window.innerWidth + 1,
          };
        })()"#).await.unwrap();
        assert_eq!(
            out,
            serde_json::json!({"stacked": true, "sameColumn": true, "fills": true, "runningNowVisible": true, "correctMode": true, "folded": true, "pipelineAfterActive": true, "noOverflow": true}),
            "width {width}"
        );
        let out = browser.eval(&page, r#"(async () => {
          const active = document.getElementById('run-active-panel');
          const top = active.getBoundingClientRect().top;
          const pipeline = document.getElementById('progress-pipeline');
          pipeline.open = true;
          const expandedStable = Math.abs(active.getBoundingClientRect().top - top) < 1
            && pipeline.getBoundingClientRect().top >= active.getBoundingClientRect().bottom - 1;
          const tabs = document.getElementById('run-tabs');
          const pulse = document.getElementById('run-progress');
          const pulseHeight = pulse.getBoundingClientRect().height;
          let selectedVisible = true;
          for (const tab of ['timeline', 'report', 'overview']) {
            document.getElementById('run-tab-' + tab).click();
            await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
            const panel = document.getElementById('run-tabpanel-' + tab);
            const box = panel.getBoundingClientRect();
            selectedVisible &&= document.getElementById('run-tab-' + tab).getAttribute('aria-selected') === 'true'
              && box.height > 0 && box.top >= tabs.getBoundingClientRect().bottom - 1
              && box.top < tabs.getBoundingClientRect().bottom + 50
              && Math.abs(pulse.getBoundingClientRect().height - pulseHeight) < 1
              && ['overview', 'timeline', 'report'].every(name =>
                document.getElementById('run-tabpanel-' + name).hidden === (name !== tab));
          }
          await new Promise(resolve => {
            pipeline.addEventListener('toggle', resolve, {once: true});
            pipeline.open = false;
          });
          return {expandedStable, selectedVisible,
            noPaneOverflow: document.getElementById('view-run').scrollWidth <= document.getElementById('view-run').clientWidth + 1};
        })()"#).await.unwrap();
        assert_eq!(
            out,
            serde_json::json!({"expandedStable": true, "selectedVisible": true, "noPaneOverflow": true}),
            "width {width}"
        );
        browser.close_page(&page).await;
    }
}

#[tokio::test]
async fn run_progress_live_pipeline_observation_and_phone_layout() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP run progress: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let mut run = RunState::new(
        fx.repo.clone(),
        "main".into(),
        "0000000".into(),
        "Make live run activity easy to follow".into(),
        fx.config.clone(),
    );
    run.status = RunStatus::Implementing;
    run.config.graph.implementers = 2;
    run.prep_complete = Some(true);
    run.driver_pid = Some(std::process::id());
    run.driver_started_at = magi::proc::process_started_at(std::process::id());
    for key in ["implement-A", "implement-B"] {
        run.seat_started("implement", key, Duration::from_secs(600), 0);
    }
    run.event("implement", "Two independent implementations dispatched");
    run.save_under(&home).unwrap();
    let base = serve_with_client_probe(
        &home,
        Queue::at(home.join("queue")),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
        ClientProbe::Run,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    for (width, theme) in [(320, "light"), (390, "light"), (1280, "dark")] {
        let page = browser
            .open_page(
                &format!("{base}#/runs/{}", run.id),
                width,
                1000,
                width <= 390,
            )
            .await
            .unwrap();
        // The global health strip and stream connection settle independently
        // of run evidence. Do not measure a live-clock update while startup
        // can still resize the page header above the run.
        browser.wait_for(&page, "window.deck && deck.state.health && deck.state.streamOpen && deck.state.detail.evidenceError === false && document.getElementById('progress-connection').textContent === 'Stream connected' && document.querySelectorAll('#run-active > li').length === 2 && document.querySelectorAll('#progress-phases .progress-implementers li').length === 2", Duration::from_secs(30)).await.unwrap();
        browser
            .eval(
                &page,
                &format!("document.documentElement.dataset.theme = '{theme}'"),
            )
            .await
            .unwrap();
        let out = browser.eval(&page, r#"(async () => {
          await deck.loadRun(deck.state.detail.id);
          await deck.observeRunProgress(true);
          await new Promise(resolve => setTimeout(resolve, 600));
          await document.fonts.ready;
          await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
          const pipeline = document.getElementById('progress-pipeline');
          const summary = pipeline.querySelector('summary');
          const row = document.querySelector('#progress-phases .progress-implementers li');
          const activeRow = document.querySelector('#run-active > li');
          const activeClock = activeRow.querySelector('[data-seat-start]');
          const phase = document.querySelector('#progress-phases li');
          const clock = row.querySelector('[data-progress-start]');
          const progress = document.getElementById('run-progress');
          const noOverflow = progress.scrollWidth <= progress.clientWidth + 1
            && pipeline.scrollWidth <= pipeline.clientWidth + 1
            && activeRow.scrollWidth <= activeRow.clientWidth + 1;
          const actual = document.getElementById('progress-activity').textContent;
          const announcement = document.getElementById('progress-announcement').textContent;
          // A previous viewport can leave this persisted panel open. Finish
          // closing it before measuring updates, including browser scroll anchoring.
          if (pipeline.open) await new Promise(resolve => {
            pipeline.addEventListener('toggle', resolve, {once: true});
            pipeline.open = false;
          });
          await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
          summary.focus({preventScroll: true});
          // Keep the individual layout and scroll contributions in the failure
          // report: a final summary coordinate alone cannot identify which
          // live clock or asynchronous observation moved the disclosure.
          const layout = () => ({
            scrollY, viewport: [innerWidth, innerHeight],
            document: [document.documentElement.clientWidth, document.documentElement.scrollHeight],
            nodes: Object.fromEntries([
              '.top', '.daemon', '#view-run .view-head', '#run-h', '#run-meta',
              '#run-progress', '#progress-freshness', '#progress-recent',
              '#run-active-panel', '#run-active > li', '#progress-pipeline',
              '#progress-pipeline summary'
            ].map(selector => {
              const node = document.querySelector(selector), rect = node.getBoundingClientRect();
              const style = getComputedStyle(node);
              return [selector, {top: rect.top, height: rect.height, width: rect.width,
                font: style.font, lineHeight: style.lineHeight, text: node.textContent.slice(0, 600)}];
            }))
          });
          const beforeLayout = layout();
          const top = summary.getBoundingClientRect().top;
          const beforeFreshness = document.getElementById("progress-freshness").textContent;
          deck.tickActive();
          await deck.observeRunProgress(true);
          const retained = document.querySelector('#progress-phases .progress-implementers li') === row
            && document.querySelector('#run-active > li') === activeRow
            && activeRow.querySelector('[data-seat-start]') === activeClock
            && document.querySelector('#progress-phases li') === phase
            && row.querySelector('[data-progress-start]') === clock;
          const stable = !pipeline.open && document.activeElement === summary
            && Math.abs(summary.getBoundingClientRect().top - top) < 1;
          const stability = stable || {closed: !pipeline.open, focused: document.activeElement === summary,
            top, after: summary.getBoundingClientRect().top, beforeLayout, afterLayout: layout(), beforeFreshness,
            freshness: document.getElementById("progress-freshness").textContent};
          pipeline.open = true;
          return {noOverflow, parallel: actual.includes('implement-A') && actual.includes('implement-B'),
            retained, stable: stability, observed: !!deck.state.detail.progressObservedAt,
            quiet: document.getElementById('progress-announcement').textContent === announcement
              && !document.querySelector('#progress-phases [data-changed="1"]'),
            implementers: document.querySelectorAll('.progress-implementers li[data-state="running"]').length,
            glyph: document.getElementById('progress-state-marker').textContent,
            complete: document.querySelector('#progress-phases li').dataset.state === 'complete'};
        })()"#).await.unwrap();
        assert_eq!(
            out,
            serde_json::json!({"noOverflow": true, "parallel": true, "retained": true, "stable": true, "observed": true, "quiet": true, "implementers": 2, "glyph": "▸", "complete": true}),
            "{width}px"
        );
        browser.call(Some(&page.session), "Emulation.setEmulatedMedia", serde_json::json!({"features": [{"name": "prefers-reduced-motion", "value": "reduce"}]})).await.unwrap();
        assert_eq!(
            browser
                .eval(
                    &page,
                    "[document.querySelector('#progress-recent li'), document.querySelector('#progress-phases .progress-marker')].every(node => getComputedStyle(node).animationName === 'none')"
                )
                .await
                .unwrap(),
            true
        );
        if let Ok(dir) = std::env::var("MAGI_PROGRESS_EVIDENCE") {
            std::fs::create_dir_all(&dir).unwrap();
            let shot = browser
                .call(
                    Some(&page.session),
                    "Page.captureScreenshot",
                    serde_json::json!({"format": "png", "captureBeyondViewport": true}),
                )
                .await
                .unwrap();
            std::fs::write(
                std::path::Path::new(&dir).join(format!("run-progress-{width}-{theme}.png.base64")),
                shot["data"].as_str().unwrap(),
            )
            .unwrap();
        }
        // Prove a fresh process observation does not mutate the run's control evidence.
        let out = browser.eval(&page, r#"(async () => {
          const original = window.fetch;
          const evidence = deck.state.detail.run;
          window.fetch = async (...args) => {
            const response = await original(...args);
            if (!String(args[0]).endsWith('/progress')) return response;
            const data = await response.json(); data.live = 'dead';
            data.progress.activity = 'Driver exited · work preserved';
            data.progress.phases.forEach(p => { if (p.state === 'current') p.state = 'paused'; });
            return new Response(JSON.stringify(data), {status: 200, headers: {'content-type': 'application/json'}});
          };
          await deck.observeRunProgress(true);
          const exited = document.getElementById('progress-activity').textContent.includes('Driver exited');
          const unchangedEvidence = evidence === deck.state.detail.run && evidence.live === 'live';
          const paused = !!document.querySelector('#progress-phases [data-state="paused"]');
          const announcement = document.getElementById('progress-announcement').textContent;
          const truthful = document.querySelectorAll('.progress-implementers li[data-state="paused"]').length === 2
            && document.getElementById('run-progress').dataset.state === 'exited'
            && getComputedStyle(document.querySelector('#progress-phases [data-state="paused"] .progress-marker')).animationName === 'none';
          window.fetch = original;
          await deck.observeRunProgress(true);
          return {exited, unchangedEvidence, paused, truthful, announced: announcement.includes("exited"),
            recovered: document.getElementById('progress-activity').textContent.includes('implement-A')};
        })()"#).await.unwrap();
        assert_eq!(
            out,
            serde_json::json!({"exited": true, "unchangedEvidence": true, "paused": true, "truthful": true, "announced": true, "recovered": true})
        );
        browser.close_page(&page).await;
    }
    let page = browser
        .open_page(&format!("{base}#/runs/{}", run.id), 390, 844, true)
        .await
        .unwrap();
    browser
        .wait_for(
            &page,
            "window.deck && deck.state.detail.evidenceError === false",
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    // The production SSE revision must carry the changed phase without navigation.
    run.active.clear();
    run.status = RunStatus::Reviewing;
    run.seat_started("review", "review-1", Duration::from_secs(600), 0);
    run.reviews = vec![1, 2]
        .into_iter()
        .map(|round| {
            serde_json::from_value(serde_json::json!({
                "round": round, "head": "abc", "reviews": [], "expected": 3, "answered": 1,
                "e2e_deferred": true
            }))
            .unwrap()
        })
        .collect();
    run.event("review", "Review panel dispatched");
    run.save_under(&home).unwrap();
    browser.wait_for(&page, "document.getElementById('progress-activity').textContent.includes('review-1') && !document.getElementById('run-active-panel').hidden && document.querySelectorAll('#run-active > li').length === 1 && document.querySelector('#run-active .seat').textContent === 'review-1'", Duration::from_secs(30)).await.unwrap();
    assert_eq!(
        browser
            .eval(
                &page,
                "document.querySelectorAll('#progress-rounds li').length"
            )
            .await
            .unwrap(),
        2
    );
    assert_eq!(browser.eval(&page, "document.getElementById('progress-rounds').textContent.includes('1/3 reviewers answered') && document.getElementById('progress-rounds').textContent.includes('verification deferred') && !document.getElementById('progress-activity').textContent.includes('round 3')").await.unwrap(), true);
    let questions = magi::ask::Questions::at(home.join("questions"));
    let mut question = magi::ask::Question::new(
        run.id.clone(),
        "review".into(),
        "review-1".into(),
        "Choose a direction".into(),
        "Owner input needed".into(),
        vec![],
    );
    questions.put(&mut question).unwrap();
    browser.wait_for(&page, "document.getElementById('progress-activity').textContent === 'Waiting for your answer'", Duration::from_secs(30)).await.unwrap();
    question.status = magi::ask::QuestionStatus::Abandoned;
    questions.put(&mut question).unwrap();
    run.active.clear();
    run.status = RunStatus::Blocked;
    run.event("review", "Review stopped with unresolved findings");
    run.save_under(&home).unwrap();
    browser
        .wait_for(
            &page,
            "document.getElementById('progress-activity').textContent === 'blocked'",
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    assert_eq!(
        browser
            .eval(
                &page,
                "document.getElementById('run-active-panel').hidden && !document.querySelector('#progress-phases .progress-implementers li[data-state=\"running\"]')"
            )
            .await
            .unwrap(),
        true
    );
    run.status = RunStatus::Merged;
    run.event("merge", "Merge confirmed");
    run.save_under(&home).unwrap();
    browser.wait_for(&page, "document.getElementById('progress-activity').textContent === 'merged' && !!document.querySelector('#progress-phases li:last-child[data-state=\"complete\"]')", Duration::from_secs(30)).await.unwrap();
    browser.close_page(&page).await;
}

/// Hold animation frames as a sleeping tab does, while store revisions arrive.
#[tokio::test]
async fn sleeping_reference_backlog_stays_bounded() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP sleeping references: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let talks = Talks::at(home.join("talks"));
    let mut chat = talk::begin(
        &talks,
        &fx.config,
        fx.repo.clone(),
        Some(&fx.config.agents[0].id),
    )
    .unwrap();
    for i in 0..300 {
        chat.turns.push(serde_json::from_value(serde_json::json!({
            "who": "agent", "body": format!("Message {i}: task@abcd\n\n`abcd` and task@beef\n\nMore task@cafe"),
            "at": "2026-11-01T00:00:00Z"
        })).unwrap());
    }
    talks.put(&mut chat).unwrap();
    let base = serve_with_client_probe(
        &home,
        Queue::at(home.join("queue")),
        talks,
        home.join("runs"),
        &fx.repo,
        ClientProbe::Connection,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    let page = browser
        .open_page(&base, 1280, 900, false)
        .await
        .expect("page");
    browser
        .wait_for(&page, "!!window.deck", Duration::from_secs(30))
        .await
        .unwrap();
    let result = browser.eval(&page, r#"(async () => {
      const source = await (await fetch('/app.js')).text();
      const code = source.slice(source.indexOf('const referenceRanges ='), source.indexOf('function setAttr('));
      let frame, calls = 0, active = 0, peak = 0;
      const root = document.createElement('div'); document.body.append(root);
      const api = new Function('el', 'postJson', 'requestAnimationFrame', code + `
        return {referenceText, refreshReferences, flushReferences,
          size: () => referencePending.size ?? referencePending.length,
          ranges: () => referenceRanges.size};`)(
        (tag, props) => Object.assign(document.createElement(tag), {textContent: props.text}),
        async (url, body) => {
          calls++; peak = Math.max(peak, ++active);
          await new Promise(resolve => setTimeout(resolve, 0)); active--;
          return body.map(item => ({watch: true, parts: [{text: item.text, href: null}]}));
        }, callback => { frame = callback; return 1; });
      for (let i = 0; i < 1200; i++) root.append(api.referenceText('task@abcd ' + i));
      const originals = [...root.childNodes];
      const start = performance.now();
      for (let i = 0; i < 120; i++) api.refreshReferences();
      const queued = api.size(), enqueueMs = performance.now() - start;
      let heartbeat = null;
      const drainStart = performance.now();
      setTimeout(() => { heartbeat = performance.now() - drainStart; }, 0);
      await api.flushReferences();
      await new Promise(resolve => setTimeout(resolve, 0));
      const out = {queued, enqueueMs, drainMs: performance.now() - drainStart, heartbeat, calls, peak,
        nodes: root.childNodes.length, reused: originals.every((node, i) => root.childNodes[i] === node)};
      // Navigating repeatedly can leave thousands of dead weak handles even
      // without a store revision. New prose must retire them incrementally.
      const retired = document.createElement('div'); root.append(retired);
      for (let i = 0; i < 5000; i++) retired.append(api.referenceText('task@dead ' + i));
      retired.remove(); root.remove();
      const next = document.createElement('div'); document.body.append(next);
      next.append(api.referenceText('task@live'));
      await api.flushReferences();
      out.rangesAfterNavigation = api.ranges();
      next.remove(); api.refreshReferences(); await api.flushReferences();
      out.rangesAfterRemoval = api.ranges();
      return out;
    })()"#).await.expect("reference backlog probe");
    eprintln!("sleeping reference backlog: {result}");
    assert_eq!(result["queued"], 1200, "one pending entry per range");
    assert_eq!(result["nodes"], 1200, "unchanged text retains DOM");
    assert_eq!(
        result["reused"], true,
        "identical decoration preserves text nodes"
    );
    assert_eq!(result["rangesAfterNavigation"], 1);
    assert_eq!(result["rangesAfterRemoval"], 0);
    assert_eq!(result["peak"], 1, "one reference request at a time");
    assert_eq!(result["calls"], 19, "one pass over the final revision");
    assert!(result["heartbeat"].as_f64().unwrap() < 1000.0, "{result}");
    browser.call(Some(&page.session), "Emulation.setEmulatedMedia", serde_json::json!({"features": [{"name": "prefers-reduced-motion", "value": "reduce"}]})).await.unwrap();
    browser
        .eval(
            &page,
            &format!(
                "location.hash = '#/chat/{}'; deck.applyRoute(); true",
                chat.id
            ),
        )
        .await
        .unwrap();
    browser.wait_for(&page, "document.querySelectorAll('#talk-turns > .turn').length === 300 || document.getElementById('talk-turns').children.length === 300", Duration::from_secs(30)).await.expect("substantial transcript");
    browser
        .wait_for(
            &page,
            "!!deck.state.talkDetail.sections",
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    browser
        .call(
            Some(&page.session),
            "HeapProfiler.collectGarbage",
            serde_json::json!({}),
        )
        .await
        .unwrap();
    let resources_before = browser
        .call(
            Some(&page.session),
            "Memory.getDOMCounters",
            serde_json::json!({}),
        )
        .await
        .unwrap();
    let recovery = browser.eval(&page, r#"(async () => {
      await deck.loadHealth({applyRevisions: true});
      const native = window.fetch, now = Date.now, ES = window.EventSource;
      const snapshot = deck.state.health;
      const accepted = [];
      let latestHealth = snapshot;
      Object.defineProperty(deck.state, 'health', {configurable: true,
        get: () => latestHealth,
        set: value => { accepted.push(value.recoveryMarker); latestHealth = value; }});
      const input = document.getElementById('f-talk-say');
      input.value = 'Retained draft'; input.focus({preventScroll: true}); input.setSelectionRange(4, 9);
      const reply = deck.state.talkReply = {id: deck.state.talkDetail.id, target: {turn: 0, message: 0}, who: 'AGENT', excerpt: 'Keep reply'};
      const attachment = {localId: 'pending-test', name: 'draft.png', status: 'done', serverId: 'pending-test', previewUrl: ''};
      deck.state.talkAttachments.items.push(attachment);
      const pane = document.getElementById('view-talk'); pane.scrollTop = 120;
      const scroll = pane.scrollTop, selected = deck.state.talkDetail.id;
      const rows = [...document.getElementById('talk-turns').children];
      const bodies = rows.map(row => row.querySelector('.turn-body') || row.querySelector('.md'));
      const elements = document.getElementById('talk-turns').querySelectorAll('*').length;
      let calls = 0, active = 0, peak = 0, release, frames = 0;
      const held = new Promise(resolve => { release = resolve; });
      const events = {};
      window.EventSource = class {
        constructor() { frames++; }
        addEventListener(type, handler) { events[type] = handler; }
      };
      deck.subscribe();
      window.fetch = async (url, init) => {
        if (!String(url).includes('/api/health')) return native(url, init);
        const index = ++calls; peak = Math.max(peak, ++active);
        await held; active--;
        return new Response(JSON.stringify({...snapshot, recoveryMarker: index}));
      };
      const first = deck.loadHealth();
      await new Promise(resolve => setTimeout(resolve, 0));
      Date.now = () => now() + 8 * 60 * 60 * 1000;
      try {
        let last;
        for (let i = 0; i < 100; i++) {
          events.error();
          deck.onPageShow({persisted: true});
          last = deck.resumeConnection();
          events.change({data: JSON.stringify({...snapshot, talks_rev: snapshot.talks_rev + '-wake'})});
        }
        // Let the single SSE fallback timer join the held recovery read.
        await new Promise(resolve => setTimeout(resolve, 3100));
        const heldCalls = calls;
        input.setRangeText(' typed during recovery', input.value.length, input.value.length, 'preserve');
        const preservedWhileHeld = !input.disabled && document.activeElement === input;
        release(); await Promise.all([first, last]);
        await new Promise(resolve => setTimeout(resolve, 300));
        return {heldCalls, calls, peak, streams: frames, marker: deck.state.health.recoveryMarker, accepted,
          preservedWhileHeld, draft: input.value, selection: [input.selectionStart, input.selectionEnd],
          reply: deck.state.talkReply === reply, attachment: deck.state.talkAttachments.items[0] === attachment,
          selected: deck.state.talkDetail.id === selected, scroll: pane.scrollTop === scroll, scrollBefore: scroll, scrollAfter: pane.scrollTop,
          rows: rows.every((row, i) => document.getElementById('talk-turns').children[i] === row),
          bodies: bodies.every((body, i) => (rows[i].querySelector('.turn-body') || rows[i].querySelector('.md')) === body),
          elementsBefore: elements, elementsAfter: document.getElementById('talk-turns').querySelectorAll('*').length};
      } finally {
        release(); window.fetch = native; Date.now = now; window.EventSource = ES;
        Object.defineProperty(deck.state, 'health', {configurable: true, writable: true, value: latestHealth});
      }
    })()"#).await.expect("recovery burst probe");
    eprintln!("sleeping recovery burst: {recovery}");
    assert_eq!(recovery["heldCalls"], 1);
    assert_eq!(recovery["calls"], 2, "one trailing read after the burst");
    assert_eq!(recovery["peak"], 1);
    assert_eq!(recovery["streams"], 1);
    assert_eq!(recovery["marker"], 2, "latest health wins");
    assert_eq!(
        recovery["accepted"],
        serde_json::json!([2]),
        "pre-wake success is ignored"
    );
    for key in [
        "preservedWhileHeld",
        "reply",
        "attachment",
        "selected",
        "scroll",
        "rows",
        "bodies",
    ] {
        assert_eq!(recovery[key], true, "{key}: {recovery}");
    }
    assert_eq!(recovery["draft"], "Retained draft typed during recovery");
    assert_eq!(recovery["selection"], serde_json::json!([4, 9]));
    assert_eq!(recovery["elementsBefore"], recovery["elementsAfter"]);
    browser
        .call(
            Some(&page.session),
            "HeapProfiler.collectGarbage",
            serde_json::json!({}),
        )
        .await
        .unwrap();
    let resources_after = browser
        .call(
            Some(&page.session),
            "Memory.getDOMCounters",
            serde_json::json!({}),
        )
        .await
        .unwrap();
    eprintln!("recovery DOM resources: {resources_before} -> {resources_after}");
    assert!(
        resources_after["jsEventListeners"].as_u64().unwrap()
            <= resources_before["jsEventListeners"].as_u64().unwrap() + 20
    );
    browser.close_page(&page).await;
}

#[tokio::test]
async fn health_recovery_continues_while_revision_loader_is_pending() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP held revision recovery: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let base = serve_with_client_probe(
        &home,
        Queue::at(home.join("queue")),
        Talks::at(home.join("talks")),
        home.join("runs"),
        &fx.repo,
        ClientProbe::Connection,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.expect("Chrome");
    let page = browser.open_page(&base, 1280, 900, false).await.unwrap();
    browser
        .wait_for(&page, "!!window.deck", Duration::from_secs(30))
        .await
        .unwrap();
    let result = browser.eval(&page, r#"(async () => {
      const native = window.fetch;
      const snapshot = await (await native('/api/health')).json();
      for (const key of Object.keys(deck.state.rev)) deck.state.rev[key] = snapshot[key + '_rev'];
      let calls = 0, decisionCalls = 0, release, decisionsHeld = true;
      const held = new Promise(resolve => { release = resolve; });
      window.fetch = async (url, init) => {
        if (String(url) === '/api/health') {
          return new Response(JSON.stringify({...snapshot, decisions_rev: 'held-revision', recoveryMarker: ++calls}));
        }
        if (String(url) === '/api/decisions') {
          decisionCalls++;
          await held;
          decisionsHeld = false;
          return new Response(JSON.stringify({unreadable: 2, items: []}));
        }
        return native(url, init);
      };
      const settledWithin = promise => new Promise((resolve, reject) => {
        const timer = setTimeout(() => resolve(false), 1000);
        promise.then(() => { clearTimeout(timer); resolve(true); }, error => { clearTimeout(timer); reject(error); });
      });
      const requests = [];
      try {
        const first = deck.loadHealth({applyRevisions: true}); requests.push(first);
        const settled = [await settledWithin(first)];
        for (const start of [() => deck.loadHealth(), () => deck.resumeConnection(), () => deck.loadHealth({explicit: true})]) {
          const next = start(); requests.push(next);
          settled.push(await settledWithin(next));
        }
        return {settled, calls, decisionCalls, decisionsHeld, marker: deck.state.health.recoveryMarker};
      } finally {
        release(); await Promise.allSettled(requests); window.fetch = native;
      }
    })()"#).await.expect("held revision recovery probe");
    eprintln!("held revision recovery: {result}");
    assert_eq!(
        result["settled"],
        serde_json::json!([true, true, true, true])
    );
    assert_eq!(
        result["calls"], 4,
        "poll, wake and Retry each read fresh health"
    );
    assert_eq!(result["decisionCalls"], 1);
    assert_eq!(result["decisionsHeld"], true);
    assert_eq!(result["marker"], 4);
    browser
        .wait_for(
            &page,
            "document.getElementById('decisions-error').textContent.includes('2 records could not be read')",
            Duration::from_secs(5),
        )
        .await
        .expect("held decisions still apply after release");
    browser.close_page(&page).await;
}

common::e2e! {
async fn chat_search_click_waits_for_early_message_in_long_transcript() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "CI requires Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let talks = Talks::at(home.join("talks"));
    let mut chat = talk::begin(&talks, &fx.config, fx.repo.clone(), None).unwrap();
    for i in 0..240 {
        let body = if i == 0 { "運用について".to_owned() }
            else if i == 18 { "Second needle 別の検索".to_owned() }
            else { format!("Question {i}\n\n{}", "Transcript paragraph.\n\n".repeat(4)) };
        talk::record(&mut chat, &talks, &body, Vec::new()).unwrap();
    }
    let base = serve_with_client_probe(&home, Queue::at(home.join("queue")), talks,
        home.join("runs"), &fx.repo, ClientProbe::TalkScroll).await;
    let mut browser = cdp::Browser::launch(&chrome).await.unwrap();
    for (width, height, mobile) in [(390, 844, true), (1280, 900, false)] {
        let page = browser.open_page(&format!("{base}#/chat"), width, height, mobile).await.unwrap();
        browser.wait_for(&page, "document.querySelector('#talks-list .card') !== null", Duration::from_secs(30)).await.unwrap();
        browser.eval(&page, r#"(() => {
          const input = document.getElementById('talks-search-input');
          input.value = '運用'; input.dispatchEvent(new Event('input', {bubbles:true}));
        })()"#).await.unwrap();
        browser.wait_for(&page, "document.querySelector('#talks-list .card[href*=message]') !== null", Duration::from_secs(30)).await.unwrap();
        browser.eval(&page, r#"(() => {
          if (document.querySelector('#talks-list .snippet-field').textContent !== 'title')
            throw new Error('expected an opener-derived title snippet');
          const native = window.fetch;
          const held = new Set();
          window.fetch = async (...args) => {
            const section = ['core', 'sections'].find(key => String(args[0]).endsWith('/' + key));
            if (section && !held.has(section)) {
              held.add(section);
              if (section === 'sections') {
                window.sectionsHeld = true;
                await new Promise(resolve => window.releaseSections = resolve);
                return native(...args);
              }
              window.coreHeld = true;
              await new Promise(resolve => window.releaseCore = resolve);
            }
            return native(...args);
          };
          window.restoreFetch = () => window.fetch = native;
          document.querySelector('#talks-list .card').click();
        })()"#).await.unwrap();
        browser.wait_for(&page, "window.coreHeld === true", Duration::from_secs(10)).await.unwrap();
        let before = browser.eval(&page, "scrollCalls.length").await.unwrap();
        assert_eq!(before, 0, "must not place at the bottom while core is pending");
        browser.eval(&page, "releaseCore()").await.unwrap();
        browser.wait_for(&page, "document.getElementById('talk-message-0-0') && scrollCalls.length > 0", Duration::from_secs(30)).await.unwrap();
        let result = browser.eval(&page, r#"(async () => {
          // Like afterTalkPaint: measure after paint, rather than inside rAF.
          const frame = () => new Promise(resolve => requestAnimationFrame(() => setTimeout(resolve, 0)));
          const visible = () => {
            const r = document.getElementById('talk-message-0-0').getBoundingClientRect();
            const pane = document.getElementById('view-talk');
            return r.top >= document.querySelector('.top').getBoundingClientRect().bottom
              && r.top < (document.getElementById('main').dataset.split === '1' ? pane.getBoundingClientRect().bottom : innerHeight);
          };
          const describe = () => JSON.stringify({rect:document.getElementById('talk-message-0-0').getBoundingClientRect().toJSON(), header:document.querySelector('.top').getBoundingClientRect().toJSON(), y:scrollY, calls:scrollCalls});
          // Placement is corrected by observers after layout settles; wait for
          // the real condition, bounded, instead of sampling a single frame.
          const settled = async () => {
            for (let i = 0; i < 120 && !visible(); i++) await frame();
            return visible();
          };
          await frame();
          if (!await settled()) return 'target hidden after core: ' + describe();
          if (!document.getElementById('talk-message-0-0').classList.contains('reply-highlight')) return 'target not highlighted';
          const shift = document.createElement('div');
          shift.style.height = '23px';
          document.getElementById('talk-turns').before(shift);
          // An existing sibling resizes while the newly inserted one is present.
          const progress = document.getElementById('talk-task-progress');
          progress.style.minHeight = `${progress.getBoundingClientRect().height + 1}px`;
          await frame();
          if (!visible()) return 'insert hid target: ' + describe();
          shift.remove();
          await frame();
          if (!visible()) return 'remove hid target: ' + describe();
          window.searchPlacement = {visible, describe};
          return 'ok';
        })()"#).await.unwrap();
        assert_eq!(result, "ok", "@{width}: {result}");
        browser.wait_for(&page, "window.sectionsHeld === true", Duration::from_secs(10)).await.unwrap();
        browser.eval(&page, "restoreFetch(); releaseSections()").await.unwrap();
        browser.wait_for(&page, "deck.state.talkDetail.sections && !document.getElementById('talk-task-progress').hasAttribute('aria-busy')", Duration::from_secs(30)).await.unwrap();
        browser.wait_for(&page, "!document.getElementById('talk-message-0-0').classList.contains('reply-highlight')", Duration::from_secs(10)).await.unwrap();
        let result = browser.eval(&page, r#"(async () => {
          // Cross the same paint boundary as afterTalkPaint before measuring.
          const frame = () => new Promise(resolve => requestAnimationFrame(() => setTimeout(resolve, 0)));
          const {visible, describe} = window.searchPlacement;
          // Placement is corrected by observers after layout settles; wait for
          // the real condition, bounded, instead of sampling a single frame.
          const settled = async () => {
            for (let i = 0; i < 120 && !visible(); i++) await frame();
            return visible();
          };
          await frame();
          if (!await settled()) return 'target hidden after sections: ' + describe();
          // Late sections above the opener must not hide the search target.
          document.getElementById('talk-task-progress').style.minHeight = '240px';
          await frame(); await frame(); await frame();
          if (!visible()) return 'header layout shift hid opener';
          await frame(); await frame();
          const calls = scrollCalls.length;
          for (let i = 0; i < 3; i++) deck.renderTalk();
          deck.state.talkDetail.talk.turns.push({who:'agent', body:'Subsequent reply', at:new Date().toISOString()});
          deck.renderTalk(); await frame(); await frame();
          if (!visible() || scrollCalls.length !== calls) return 'render overrode target: ' + JSON.stringify({rect:document.getElementById('talk-message-0-0').getBoundingClientRect().toJSON(), header:document.querySelector('.top').getBoundingClientRect().toJSON(), calls, scrollCalls});
          // Re-clicking an identical result must explicitly reposition it.
          window.dispatchEvent(new WheelEvent('wheel'));
          const pane = document.getElementById('view-talk');
          if (document.getElementById('main').dataset.split === '1') pane.scrollTop = pane.scrollHeight;
          else window.scrollTo({top:document.documentElement.scrollHeight, behavior:'instant'});
          document.querySelector('#talks-list .card').click();
          await frame(); await frame();
          if (!visible()) return 'repeat click did not reposition';
          const input = document.getElementById('talks-search-input');
          input.value = '別の検索'; input.dispatchEvent(new Event('input', {bubbles:true}));
          let card;
          for (let i = 0; i < 600; i++) {
            await frame();
            card = document.querySelector('#talks-list .card[href*="message/18/0"]');
            if (card) break;
          }
          if (!card) return 'second search did not resolve';
          card.click(); await frame(); await frame();
          const second = document.getElementById('talk-message-18-0').getBoundingClientRect();
          if (second.top < document.querySelector('.top').getBoundingClientRect().bottom || second.top >= innerHeight)
            return 'same conversation target change did not reposition';
          // A normal link to this same conversation restores tail placement.
          const plain = document.createElement('a');
          plain.href = '#/chat/' + deck.state.talkDetail.id;
          document.body.append(plain); plain.click(); plain.remove();
          for (let i = 0; i < 120 && location.hash.includes('/message/'); i++) await frame();
          await frame(); await frame();
          if (location.hash.includes('/message/')) return 'plain link did not navigate';
          const tailAfterPlain = document.getElementById('talk-turns').lastElementChild.getBoundingClientRect();
          const bottom = document.getElementById('main').dataset.split === '1'
            ? pane.getBoundingClientRect().bottom : innerHeight;
          if (tailAfterPlain.top < document.querySelector('.top').getBoundingClientRect().bottom || tailAfterPlain.top >= bottom)
            return 'plain link did not restore tail';
          if (visible()) return 'plain link retained search target';
          card.click();
          for (let i = 0; i < 120 && !location.hash.includes('/message/'); i++) await frame();
          await frame(); await frame();
          // A transcript edit can shift array positions. Re-identify only an
          // unambiguous message with the original timestamp and text evidence.
          const chat = deck.state.talkDetail.talk;
          chat.turns.unshift({who:'operator', body:'Inserted history', at:'2020-01-01T00:00:00Z'});
          card.click(); await frame(); await frame();
          const relocated = document.getElementById('talk-message-19-0').getBoundingClientRect();
          if (relocated.top < document.querySelector('.top').getBoundingClientRect().bottom || relocated.top >= innerHeight)
            return 'shifted target was not recovered';
          chat.turns[19].body = 'Replaced history';
          if (chat.turns[19].messages?.length) chat.turns[19].messages[0].body = 'Replaced history';
          card.click(); await frame(); await frame();
          const tail = document.getElementById('talk-turns').lastElementChild.getBoundingClientRect();
          if (tail.top >= innerHeight || !document.getElementById('talk-error').textContent.includes('matching message'))
            return 'missing target did not report and fall back';
          return 'ok';
        })()"#).await.unwrap();
        assert_eq!(result, "ok", "@{width}: {result}");
        browser.close_page(&page).await;
    }
}
}

common::e2e! {
async fn long_chat_open_and_switch_position_immediately() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "CI requires Chrome");
        eprintln!("SKIP web_render: no Chrome/Chromium found");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let talks = Talks::at(home.join("talks"));
    let mut ids = Vec::new();
    for topic in ["First", "Second"] {
        let mut chat = talk::begin(&talks, &fx.config, fx.repo.clone(), None).unwrap();
        for i in 0..240 {
            talk::record(&mut chat, &talks, &format!("{topic} question {i}\n\n{}", "Transcript paragraph.\n\n".repeat(4)), Vec::new()).unwrap();
        }
        ids.push(chat.id);
    }
    let base = serve_with_client_probe(&home, Queue::at(home.join("queue")), talks,
        home.join("runs"), &fx.repo, ClientProbe::TalkScroll).await;
    let mut browser = cdp::Browser::launch(&chrome).await.unwrap();
    for (width, height, mobile) in [(390, 844, true), (1280, 900, false)] {
        let page = browser.open_page(&format!("{base}#/chat/{}", ids[0]), width, height, mobile).await.unwrap();
        browser.wait_for(&page, "window.scrollCalls?.length > 0", Duration::from_secs(30)).await.unwrap();
        browser.call(Some(&page.session), "Emulation.setEmulatedMedia", serde_json::json!({"features": [{"name": "prefers-reduced-motion", "value": "no-preference"}]})).await.unwrap();
        let script = r##"(async () => {
          const fails = [], check = (ok, why) => { if (!ok) fails.push(why); };
          const frame = () => new Promise(requestAnimationFrame);
          const pane = document.getElementById('view-talk');
          const split = document.getElementById('main').dataset.split === '1';
          const position = () => split ? pane.scrollTop : scrollY;
          const move = top => split ? pane.scrollTo({top, behavior:'instant'}) : window.scrollTo({top, behavior:'instant'});
          const last = () => document.getElementById('talk-turns').lastElementChild;
          const aligned = () => {
            const rect = last().getBoundingClientRect();
            const gap = Math.ceil(document.querySelector('.top').getBoundingClientRect().height) + 4;
            return rect.top >= gap - 1 && rect.top < (split ? pane.getBoundingClientRect().bottom : innerHeight);
          };
          const stable = async label => {
            let previous = position(), quiet = 0;
            // Deferred sections and font layout can move the scroll limit. Require
            // stability across frames within a fixed budget, without a timed sleep.
            for (let i = 0; i < 12 && quiet < 4; i++) {
              await frame();
              const next = position();
              quiet = Math.abs(next - previous) <= 1 ? quiet + 1 : 0;
              previous = next;
            }
            check(quiet === 4, label + ': still moving');
            check(aligned(), label + ': latest turn hidden');
          };
          await stable('direct open');
          check(scrollCalls.length === 1 && scrollCalls[0].behavior === 'instant', 'direct open must place once instantly');
          // Wait ticks and unchanged transcript refreshes must not reposition.
          for (let i = 0; i < 3; i++) deck.renderTalk();
          await frame();
          check(scrollCalls.length === 1, 'unchanged render repositioned');
          // Isolate our correction from the browser's native scroll anchoring.
          pane.style.overflowAnchor = 'none';
          document.body.style.overflowAnchor = 'none';
          deck.scheduleTalkPosition(true); await frame();
          const beforeShift = scrollCalls.length;
          // A real size change above the anchor is corrected without animation.
          document.querySelector('#talk-turns > li').style.minHeight = '900px';
          await frame(); await frame(); await frame();
          await stable('layout shift');
          check(scrollCalls.length === beforeShift + 1, 'layout shift was not corrected once');
          check(scrollCalls.every(c => c.behavior === 'instant'), 'layout shift animated');
          // Explicit scrolling wins over the temporary layout correction window.
          window.dispatchEvent(new WheelEvent('wheel'));
          move(500);
          await frame();
          const reading = position(), calls = scrollCalls.length;
          document.querySelector('#talk-turns > li').style.minHeight = '1200px';
          deck.state.talkDetail.talk.turns.push({who:'agent', body:'Reply while reading', at:new Date().toISOString()});
          deck.renderTalk();
          await frame(); await frame();
          check(Math.abs(position() - reading) <= 1 && scrollCalls.length === calls, 'history reader moved');
          const navigate = async id => {
            location.hash = '#/chat/' + id;
            for (let i = 0; i < 600; i++) {
              await frame();
              if (deck.state.talkDetail.talk?.id === id && scrollCalls.some(c => c.id === id)) return;
            }
            throw new Error('conversation did not load');
          };
          scrollCalls.length = 0;
          await navigate('__SECOND__');
          await stable('switch');
          check(scrollCalls.length === 1 && scrollCalls[0].behavior === 'instant', 'switch must place once instantly');
          // Cancel a queued placement even when navigation happens in the same frame.
          scrollCalls.length = 0;
          deck.scheduleTalkPosition(true);
          location.hash = '#/chat/__FIRST__'; deck.applyRoute();
          location.hash = '#/chat/__SECOND__'; deck.applyRoute();
          await navigate('__SECOND__');
          await stable('rapid switch');
          check(scrollCalls.every(c => c.id === '__SECOND__' && c.behavior === 'instant'), 'stale or animated rapid switch');
          scrollCalls.length = 0;
          deck.scheduleTalkPosition(true);
          window.dispatchEvent(new PointerEvent('pointerdown'));
          await frame();
          check(scrollCalls.length === 0, 'input did not cancel queued placement');
          // Tail following retains gentle motion only for nearby new turns.
          window.dispatchEvent(new WheelEvent('wheel'));
          move(split ? pane.scrollHeight : document.documentElement.scrollHeight);
          await frame();
          scrollCalls.length = 0;
          const chat = deck.state.talkDetail.talk;
          chat.turns.push({who:'agent', body:'New reply', at:new Date().toISOString()});
          deck.renderTalk(); await frame();
          check(scrollCalls.length === 1 && scrollCalls[0].behavior === 'smooth', 'nearby new reply did not follow: ' + JSON.stringify({calls: scrollCalls, reduced: matchMedia('(prefers-reduced-motion: reduce)').matches, top: last().getBoundingClientRect().top, position: position(), viewport: innerHeight}));
          // Reduced motion overrides even an explicit smooth request, with real scrolling.
          const nativeMatch = window.matchMedia;
          window.matchMedia = query => query.includes('prefers-reduced-motion') ? {matches:true} : nativeMatch.call(window, query);
          scrollCalls.length = 0;
          deck.scheduleTalkPosition(false); await frame();
          window.matchMedia = nativeMatch;
          check(scrollCalls.length === 1 && scrollCalls[0].behavior === 'instant', 'reduced motion animated');
          move(split ? pane.scrollHeight : document.documentElement.scrollHeight);
          await frame();
          scrollCalls.length = 0;
          for (let i = 0; i < 50; i++) chat.turns.push({who:'agent', body:'Bulk reply paragraph.\n\n'.repeat(10), at:new Date().toISOString()});
          deck.renderTalk(); await frame();
          check(scrollCalls.length === 1 && scrollCalls[0].behavior === 'instant', 'distant tail follow animated');
          return fails;
        })()"##.replace("__FIRST__", &ids[0]).replace("__SECOND__", &ids[1]);
        let result = browser.eval(&page, &script).await.unwrap();
        assert_eq!(result, serde_json::json!([]), "@{width}: {result}");
        browser.close_page(&page).await;
    }
}
}

#[tokio::test]
async fn task_blocker_actions_are_mobile_read_only_navigation() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP task blockers: no Chrome");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let queue = Queue::at(home.join("queue"));
    let talks = Talks::at(home.join("talks"));
    let chat = talk::begin(&talks, &fx.config, fx.repo.clone(), None).unwrap();
    let mut held = Task::new(
        "Manually held dependency".into(),
        "Inspect".into(),
        fx.repo.clone(),
        Source::Human,
    );
    held.hold_manual(Some("Operator maintenance".into()));
    held.chat = Some(chat.id.clone());
    queue.put(&mut held).unwrap();
    let questions = magi::ask::Questions::at(home.join("questions"));
    let mut decision = magi::ask::Question::new(
        "run".into(),
        "node".into(),
        "seat".into(),
        "Choose recovery".into(),
        "Recovery context".into(),
        vec![],
    );
    decision.routed_task = Some(held.id.clone());
    decision.routed_chat = Some(chat.id.clone());
    questions.put(&mut decision).unwrap();
    let mut running = Task::new(
        "Progressing dependency".into(),
        "Inspect".into(),
        fx.repo.clone(),
        Source::Human,
    );
    running.status = TaskStatus::Running;
    queue.put(&mut running).unwrap();
    let mut blocked = Task::new(
        "Blocked task".into(),
        "Inspect".into(),
        fx.repo.clone(),
        Source::Human,
    );
    blocked.hold_machine(magi::disk::gate(2_667_941_888, 3_221_225_472));
    blocked.machine_hold_cause = Some(magi::queue::MachineHoldCause::DiskCapacity {
        reason: blocked.hold_reason.clone().unwrap_or_default(),
        before_start: false,
    });
    blocked.block(
        vec![
            held.id.clone(),
            decision.id.clone(),
            "missing-record".into(),
            running.id.clone(),
        ],
        Some("Waiting for recovery decision".into()),
    );
    queue.put(&mut blocked).unwrap();
    let mut disk_held = Task::new(
        "Held disk recovery".into(),
        "Inspect".into(),
        fx.repo.clone(),
        Source::Human,
    );
    disk_held.hold_machine(magi::disk::gate(2_667_941_888, 3_221_225_472));
    disk_held.chat = Some(chat.id.clone());
    queue.put(&mut disk_held).unwrap();
    let mut recovery = magi::ask::Question::new(
        disk_held.id.clone(),
        magi::triage::NODE.into(),
        "triage".into(),
        "Resume disk recovery?".into(),
        String::new(),
        vec![],
    );
    recovery.routed_task = Some(disk_held.id.clone());
    recovery.routed_chat = Some(chat.id.clone());
    questions.put(&mut recovery).unwrap();
    let base = serve(&home, queue.clone(), talks, home.join("runs"), &fx.repo).await;
    let mut browser = cdp::Browser::launch(&chrome).await.unwrap();
    let page = browser
        .open_page(&format!("{base}#/tasks/{}", blocked.id), 390, 844, true)
        .await
        .unwrap();
    browser
        .wait_for(
            &page,
            "document.querySelectorAll('#task-actions-blockers li').length === 4",
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    let result = browser.eval(&page, r##"(() => {
        const check = (ok, msg) => { if (!ok) throw new Error(msg); };
        window.blockerWrites = [];
        const fetch = window.fetch;
        window.fetch = (url, options) => {
            // Reference lookup uses a read-only bulk POST while rendering text.
            if (options?.method && options.method !== 'GET' && url !== '/api/references') window.blockerWrites.push([url, options.method]);
            return fetch(url, options);
        };
        document.querySelector('#task-actions-fab').click();
        const box = document.querySelector('#task-actions-blockers');
        check(box.getBoundingClientRect().top < innerHeight, 'blockers first in sheet');
        check(box.textContent.includes('Waiting for recovery decision'), 'dependency reason');
        check(box.textContent.includes('2667941888') && box.textContent.includes('3221225472'), 'disk evidence');
        check(box.textContent.includes('restores held') && box.textContent.includes('not current capacity'), 'recovery semantics');
        check(box.querySelectorAll('li').length === 4, 'all blockers');
        check(box.textContent.includes('Hold overrides this dependency wait and clears its dependency references'), 'hold overrides rather than preserves dependencies');
        check(box.querySelector('h3').textContent === 'Machine hold recovery', 'machine hold heading');
        const progress = box.querySelectorAll('li')[3].textContent;
        check(progress.includes('No operator action needed') && progress.includes('wait for it to complete'), 'progressing blocker only needs waiting');
        check(box.querySelectorAll('li')[0].textContent.includes('Inspect this blocker for resolution or recovery'), 'held dependency needs inspection');
        check(box.querySelectorAll('li')[2].querySelector('a') === null, 'missing record has no guessed link');
        check(box.querySelector('a[href^="#/chat/"]'), 'owning chat navigation');
        check(box.textContent === document.querySelector('#task-blockers').textContent, 'shared detail explanation');
        for (const a of box.querySelectorAll('a')) {
            const r = a.getBoundingClientRect();
            check(r.left >= 0 && r.right <= innerWidth && r.height >= (matchMedia('(min-width: 720px) and (pointer: fine)').matches ? 24 : 44), 'mobile tap target fits');
        }
        check(document.documentElement.scrollWidth <= innerWidth, 'no overflow');
        box.querySelector('a[href^="#/tasks/"]').click();
        check(!document.querySelector('#task-actions-sheet').open, 'navigation closes modal');
        return true;
    })()"##).await.unwrap();
    assert_eq!(result, true);
    browser
        .wait_for(
            &page,
            "document.querySelector('#task-h').textContent === 'Manually held dependency' && document.querySelector('#task-actions-blockers').textContent.includes('Held, not blocked')",
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    let result = browser.eval(&page, r##"(() => {
        document.querySelector('#task-actions-fab').click();
        const box = document.querySelector('#task-actions-blockers');
        return {text: box.textContent, links: box.querySelectorAll('a').length, writes: window.blockerWrites};
    })()"##).await.unwrap();
    assert!(
        result["text"]
            .as_str()
            .unwrap()
            .contains("Held, not blocked")
    );
    assert!(
        result["text"]
            .as_str()
            .unwrap()
            .contains("explicitly Release")
    );
    assert!(
        !result["text"]
            .as_str()
            .unwrap()
            .contains("Resolve blockers")
    );
    assert!(
        result["text"]
            .as_str()
            .unwrap()
            .contains("Manual hold recovery")
    );
    assert_eq!(result["links"], 0);
    assert_eq!(result["writes"], serde_json::json!([]));
    browser
        .eval(&page, &format!("location.hash = '#/tasks/{}'", blocked.id))
        .await
        .unwrap();
    browser
        .wait_for(
            &page,
            "document.querySelectorAll('#task-actions-blockers li').length === 4",
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    // A decision can settle before the scheduler changes the blocked task.
    // Its own revision must refresh the explanation and destination in place.
    questions
        .update(&decision.id, |q| {
            q.status = magi::ask::QuestionStatus::Answered;
            Ok(())
        })
        .unwrap();
    browser.wait_for(&page,
        "document.querySelector('#task-actions-blockers').textContent.includes('Decision recorded; waiting for the scheduler')",
        Duration::from_secs(30)).await.unwrap();
    browser
        .eval(
            &page,
            r##"(() => {
        document.querySelector('#task-actions-fab').click();
        document.querySelector('#task-actions-blockers a[href^="#/chat/"]').click();
    })()"##,
        )
        .await
        .unwrap();
    browser
        .wait_for(
            &page,
            "!document.querySelector('#view-talk').hidden",
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    assert_eq!(
        browser.eval(&page, "window.blockerWrites").await.unwrap(),
        serde_json::json!([])
    );
    assert_eq!(
        browser
            .eval(&page, "document.querySelector('#task-actions-sheet').open")
            .await
            .unwrap(),
        false
    );
    assert_eq!(
        queue.get(&blocked.id).unwrap().blocked_by,
        blocked.blocked_by
    );
    assert_eq!(queue.get(&held.id).unwrap().status, TaskStatus::Held);
    browser
        .eval(
            &page,
            &format!("location.hash = '#/tasks/{}'", disk_held.id),
        )
        .await
        .unwrap();
    browser.wait_for(&page, "document.querySelector('#task-actions-blockers').textContent.includes('Resume disk recovery?')", Duration::from_secs(30)).await.unwrap();
    let result = browser.eval(&page, r##"(() => {
        document.querySelector('#task-actions-fab').click();
        const box = document.querySelector('#task-actions-blockers');
        const text = box.textContent;
        if (!text.includes('Held, not blocked') || !text.includes('Disk recovery alone will not resume')) throw new Error('pending recovery must gate disk recovery');
        const link = box.querySelector('a[href^="#/chat/"]');
        if (!link || !text.includes('Recovery decision pending')) throw new Error('owning chat recovery route missing');
        link.click();
        return window.blockerWrites;
    })()"##).await.unwrap();
    assert_eq!(result, serde_json::json!([]));
    assert_eq!(queue.get(&disk_held.id).unwrap().status, TaskStatus::Held);
    browser.close_page(&page).await;
}

#[tokio::test]
async fn phone_pending_decisions_link_to_exact_inquiry_without_settling_it() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "Chrome required in CI");
        eprintln!("SKIP pending decisions phone navigation: no Chrome");
        return;
    };
    let fx = common::fixture(common::home_lock().await, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("pending-phone");
    let queue = Queue::at(home.join("queue"));
    let talks = Talks::at(home.join("talks"));
    let chat = talk::begin(&talks, &fx.config, fx.repo.clone(), Some("alpha")).unwrap();
    let mut task = Task::new(
        "Pending work".into(),
        "Work".into(),
        fx.repo.clone(),
        Source::Human,
    );
    task.chat = Some(chat.id.clone());
    queue.put(&mut task).unwrap();
    let outbox = magi::task_inquiry::Outbox::at(&home);
    let inquiry = outbox
        .file(
            &task,
            None,
            "implement".into(),
            "変更方針の判断が必要",
            "この問い合わせへの回答をチャットで相談してください。",
        )
        .unwrap();
    outbox.deliver(&queue, &talks, &inquiry.id).unwrap();
    let questions = magi::ask::Questions::at(home.join("questions"));
    let mut legacy = magi::ask::Question::new(
        String::new(),
        "ask".into(),
        "operator".into(),
        "従来の単発問い合わせ".into(),
        "移行中も回答経路を維持する".into(),
        vec![],
    );
    questions.put(&mut legacy).unwrap();
    questions.beat(&legacy.id, magi::ask::WaiterKind::Asker);
    let base = serve(&home, queue, talks, home.join("runs"), &fx.repo).await;
    let mut browser = cdp::Browser::launch(&chrome).await.unwrap();
    let page = browser
        .open_page(&format!("{base}#/decisions"), 390, 844, true)
        .await
        .unwrap();
    browser
        .wait_for(
            &page,
            "document.querySelectorAll('#decisions-list .decision-card').length === 1",
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    let measure = browser.eval(&page, r##"(() => {
      const card = document.querySelector('#decisions-list .decision-card');
      const links = [...card.querySelectorAll('a')];
      const dock = document.querySelector('.dock [data-nav="decisions"], [data-nav="decisions"].dock-item');
      const bounds = card.getBoundingClientRect();
      return { text: card.innerText, links: links.map(a => a.hash), dock: !!dock && dock.getBoundingClientRect().height > 0,
        fits: bounds.left >= 0 && bounds.right <= innerWidth,
        touch: links.every(a => a.getBoundingClientRect().height >= 44) };
    })()"##).await.unwrap();
    assert_eq!(measure["fits"], true, "{measure}");
    assert_eq!(measure["touch"], true, "{measure}");
    assert_eq!(measure["dock"], true, "{measure}");
    assert!(measure["text"].as_str().unwrap().contains("Awaiting owner"));
    assert!(measure["links"].as_array().unwrap().iter().any(|link| {
        link.as_str()
            .unwrap()
            .contains(&format!("/inquiry/{}", inquiry.id))
    }));
    // Follow the shipped link, rather than synthesizing a different route.
    browser.eval(&page, "[...document.querySelectorAll('#decisions-list a')].find(a => a.hash.includes('/inquiry/')).click()").await.unwrap();
    browser.wait_for(&page, "!document.getElementById('talk-inquiry').hidden && document.getElementById('talk-inquiry').innerText.includes('この問い合わせへの回答')", Duration::from_secs(30)).await.unwrap();
    assert_eq!(
        outbox.get(&inquiry.id).unwrap().decision.unwrap().status,
        magi::task_decision::Status::AwaitingOwner
    );
    browser
        .eval(&page, "location.hash = '#/decisions'")
        .await
        .unwrap();
    browser.wait_for(&page, "!document.getElementById('view-decisions').hidden && document.querySelectorAll('#decisions-list .decision-card').length === 1", Duration::from_secs(30)).await.unwrap();
    assert!(console_problems(&browser.take_events(&page.session)).is_empty());
    // Follow the compatibility entry that remains necessary while non-task
    // foreground questions still exist, then answer through the real UI.
    browser
        .eval(
            &page,
            "document.querySelector('#view-decisions a[href=\"#/questions\"]').click()",
        )
        .await
        .unwrap();
    browser.wait_for(&page, "!document.getElementById('view-questions').hidden && !!document.querySelector('#questions-list .ask-free textarea:not(:disabled)')", Duration::from_secs(30)).await.unwrap();
    browser.eval(&page, "(() => { const form = document.querySelector('#questions-list .ask-free'); form.querySelector('textarea').value = '確認済み'; form.querySelector('button').click(); })()").await.unwrap();
    browser.wait_for(&page, "[...document.querySelectorAll('#questions-list .ask')].some(row => row.textContent.includes('確認済み') && row.textContent.includes('Decided'))", Duration::from_secs(30)).await.unwrap();
    assert_eq!(
        questions.get(&legacy.id).unwrap().resolution().as_deref(),
        Some("確認済み")
    );
    assert!(console_problems(&browser.take_events(&page.session)).is_empty());
    browser.close_page(&page).await;
}

// Real mobile controls with delayed/missing transport responses. The fixture
// owns its home and binds port 0; no live agent or operator history is used.
#[tokio::test]
async fn chat_close_is_scoped_and_does_not_wait_for_the_list() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "CI requires Chrome");
        eprintln!("SKIP web_render: no Chrome/Chromium found");
        return;
    };
    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let talks = Talks::at(home.join("talks"));
    let mut first = talk::begin(&talks, &fx.config, fx.repo.clone(), None).unwrap();
    talk::record(&mut first, &talks, "First conversation", Vec::new()).unwrap();
    first.turns.push(
        serde_json::from_value(serde_json::json!({
            "who": "agent", "body": "Reply complete", "at": first.created_at
        }))
        .unwrap(),
    );
    talks.put(&mut first).unwrap();
    let second = talk::begin(&talks, &fx.config, fx.repo.clone(), None).unwrap();
    let base = serve(
        &home,
        Queue::at(home.join("queue")),
        talks.clone(),
        home.join("runs"),
        &fx.repo,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome).await.unwrap();
    let page = browser
        .open_page(&format!("{base}#/chat/{}", first.id), 390, 844, true)
        .await
        .unwrap();
    let w = Duration::from_secs(30);
    browser.wait_for(&page, "document.querySelector('#talk-turns')?.textContent.includes('Reply complete') && !document.querySelector('#talk-close-go').hidden", w).await.unwrap();
    let enabled = browser.eval(&page, r#"(() => {
        const b = document.querySelector('#talk-close-go');
        b.scrollIntoView({block:'center'});
        const style = getComputedStyle(b), r = b.getBoundingClientRect();
        return {disabled:b.disabled, opacity:style.opacity, quiet:b.classList.contains('btn-quiet'),
            visible:r.width > 0 && r.height > 0, hit:b.contains(document.elementFromPoint(r.x+r.width/2,r.y+r.height/2))};
    })()"#).await.unwrap();
    assert_eq!(
        enabled,
        serde_json::json!({"disabled":false,"opacity":"1","quiet":false,"visible":true,"hit":true})
    );
    if let Ok(dir) = std::env::var("MAGI_CHAT_CLOSE_EVIDENCE") {
        std::fs::create_dir_all(&dir).unwrap();
        let shot = browser
            .call(
                Some(&page.session),
                "Page.captureScreenshot",
                serde_json::json!({"format": "png"}),
            )
            .await
            .unwrap();
        std::fs::write(
            std::path::Path::new(&dir).join("chat-close-390.png.base64"),
            shot["data"].as_str().unwrap(),
        )
        .unwrap();
    }

    // Unsent text is preserved, with an actionable reason.
    browser.eval(&page, "const input = document.querySelector('#f-talk-say'); input.value = 'Keep this draft'; input.dispatchEvent(new Event('input', {bubbles:true})); true").await.unwrap();
    browser.wait_for(&page, "document.querySelector('#talk-close-go').disabled && document.querySelector('#talk-close-reason').textContent.includes('unsent')", w).await.unwrap();
    browser
        .eval(
            &page,
            "document.querySelector('#talk-close-go').click(); true",
        )
        .await
        .unwrap();
    assert_eq!(talks.get(&first.id).unwrap().status, talk::TalkStatus::Open);
    assert_eq!(
        browser
            .eval(&page, "document.querySelector('#f-talk-say').value")
            .await
            .unwrap(),
        "Keep this draft"
    );
    browser
        .eval(
            &page,
            "input.value = ''; input.dispatchEvent(new Event('input', {bubbles:true})); true",
        )
        .await
        .unwrap();

    // Delay the mutation and all subsequent list reads. Returning an old list
    // snapshot after confirmation must not reopen the local card.
    browser
        .eval(
            &page,
            r#"(() => {
        const native = window.fetch.bind(window);
        window.releaseClose = null; window.releaseLists = [];
        window.closedPaths = [];
        window.fetch = async (url, init) => {
            const path = String(url);
            if (path.endsWith('/close')) {
                await new Promise(resolve => window.releaseClose = resolve);
                const response = await native(url, init);
                if (response.ok) window.closedPaths.push(path);
                return response;
            }
            if (path.startsWith('/api/talks?') || path.startsWith('/api/talks/page')) {
                const response = await native(url, init);
                await new Promise(resolve => window.releaseLists.push(resolve));
                return response;
            }
            return native(url, init);
        };
        document.querySelector('#talk-close-go').click();
        return true;
    })()"#,
        )
        .await
        .unwrap();
    browser.wait_for(&page, "typeof releaseClose === 'function' && document.querySelector('#talk-close-go').textContent === 'Closing…'", w).await.unwrap();
    browser
        .eval(
            &page,
            &format!("location.hash = '#/chat/{}'; true", second.id),
        )
        .await
        .unwrap();
    browser.wait_for(&page, &format!("document.querySelector('#talk-meta')?.title.startsWith('{}\\n') && !document.querySelector('#talk-close-go').disabled && document.querySelector('#talk-close-go').getAttribute('aria-busy') !== 'true'", second.id), w).await.unwrap();
    // Start another close before the old request finishes.
    browser.eval(&page, r#"window.releaseFirst = releaseClose; document.querySelector('#talk-close-go').click(); true"#).await.unwrap();
    browser
        .wait_for(&page, "releaseClose !== releaseFirst", w)
        .await
        .unwrap();
    // Reproduce the old wait's false positive: a list response can arrive
    // while neither close has even been sent to the server.
    browser
        .eval(&page, "void fetch('/api/talks?page_size=1'); true")
        .await
        .unwrap();
    browser
        .wait_for(&page, "releaseLists.length > 0", w)
        .await
        .unwrap();
    assert_eq!(talks.get(&first.id).unwrap().status, talk::TalkStatus::Open);
    assert_eq!(
        talks.get(&second.id).unwrap().status,
        talk::TalkStatus::Open
    );
    assert_eq!(browser.eval(&page, "closedPaths.length").await.unwrap(), 0);
    eprintln!("Reproduced: list wait satisfied while both close requests remain unsent");
    browser.eval(&page, "releaseFirst(); true").await.unwrap();
    // Only this conversation's successful mutation response proves its close
    // completed. Keep every list response blocked throughout both closes.
    browser
        .wait_for(
            &page,
            &format!(
                "closedPaths.includes('/api/talks/{}/close') && releaseLists.length > 0",
                first.id
            ),
            w,
        )
        .await
        .unwrap();
    assert_eq!(
        browser
            .eval(&page, "document.querySelector('#talk-close-go').disabled")
            .await
            .unwrap(),
        true
    );
    assert_eq!(
        browser
            .eval(
                &page,
                "document.querySelector('#talk-close-go').textContent"
            )
            .await
            .unwrap(),
        "Closing…"
    );
    assert_eq!(
        talks.get(&first.id).unwrap().status,
        talk::TalkStatus::Closed
    );
    browser.eval(&page, "releaseClose(); true").await.unwrap();
    browser.wait_for(&page, &format!("closedPaths.includes('/api/talks/{}/close') && releaseLists.length > 0 && !document.querySelector('#talk-reopen-go').hidden && !document.querySelector('#talk-reopen-go').disabled", second.id), w).await.unwrap();
    assert_eq!(
        talks.get(&second.id).unwrap().status,
        talk::TalkStatus::Closed
    );
    browser
        .eval(
            &page,
            "releaseLists.splice(0).forEach(release => release()); true",
        )
        .await
        .unwrap();

    // The server commits reopen, then its response is lost. Core recovery
    // confirms the real state instead of claiming the write failed.
    browser
        .eval(
            &page,
            r#"(() => {
        const native = window.fetch.bind(window);
        window.fetch = async (url, init) => {
            const response = await native(url, init);
            if (String(url).endsWith('/reopen')) throw new Error('simulated lost response');
            return response;
        };
        document.querySelector('#talk-reopen-go').click();
        return true;
    })()"#,
        )
        .await
        .unwrap();
    browser.wait_for(&page, "!document.querySelector('#talk-close-go').hidden && !document.querySelector('#talk-close-go').disabled && document.querySelector('#talk-error').textContent.includes('confirmed after')", w).await.unwrap();
    assert_eq!(
        talks.get(&second.id).unwrap().status,
        talk::TalkStatus::Open
    );

    // A known failed request leaves the conversation open and permits retry.
    browser
        .eval(
            &page,
            r#"(() => {
        const native = window.fetch.bind(window);
        window.fetch = (url, init) => String(url).endsWith('/close')
            ? Promise.reject(new Error('simulated request failure')) : native(url, init);
        document.querySelector('#talk-close-go').click();
        return true;
    })()"#,
        )
        .await
        .unwrap();
    browser.wait_for(&page, "!document.querySelector('#talk-close-go').disabled && document.querySelector('#talk-error').textContent.includes('Conversation is open')", w).await.unwrap();
    assert_eq!(
        talks.get(&second.id).unwrap().status,
        talk::TalkStatus::Open
    );
    browser
        .eval(
            &page,
            "releaseLists.splice(0).forEach(release => release()); true",
        )
        .await
        .unwrap();
    browser.close_page(&page).await;
}

/// The Chat list's "Unread only" toggle filters loaded conversations without
/// altering sort order, read-marking rules, or the open conversation pane,
/// reflects live unread/read/mark-all changes, composes with search and paging,
/// and stays usable with zero overflow on desktop split and mobile viewports.
#[tokio::test]
async fn chat_unread_only_toggle_filters_list_and_tracks_updates() {
    let Some(chrome) = cdp::find_chrome() else {
        assert!(std::env::var_os("CI").is_none(), "CI requires Chrome");
        eprintln!("SKIP web_render: no Chrome/Chromium found");
        return;
    };

    let guard = common::home_lock().await;
    let fx = common::fixture(guard, common::Judges::Unanimous, false);
    let home = fx.tmp.path().join("magi-home");
    let talks = Talks::at(home.join("talks"));
    let agent = fx.config.agents[0].id.clone();

    let seed_talk = |id: &str,
                     created_at: &str,
                     status: talk::TalkStatus,
                     prompt: &str,
                     reply: Option<(&str, &str)>|
     -> talk::Talk {
        let mut t = talk::begin(&talks, &fx.config, fx.repo.clone(), Some(&agent)).unwrap();
        let old_id = t.id.clone();
        t.id = id.to_owned();
        t.created_at = created_at.parse().unwrap();
        t.status = status;
        let _ = std::fs::remove_file(talks.path_of(&old_id));
        t.turns.push(
            serde_json::from_value(serde_json::json!({
                "who": "operator",
                "body": prompt,
                "at": created_at,
            }))
            .unwrap(),
        );
        if let Some((body, at)) = reply {
            t.turns.push(
                serde_json::from_value(serde_json::json!({
                    "who": "agent",
                    "body": body,
                    "at": at,
                }))
                .unwrap(),
            );
        }
        talks.put(&mut t).unwrap();
        t
    };

    let mut read_open = seed_talk(
        "20261020-050000-aa01",
        "2026-10-20T05:00:00Z",
        talk::TalkStatus::Open,
        "Read open readonlytoken",
        None,
    );
    let unread_open_newer = seed_talk(
        "20261020-040000-aa02",
        "2026-10-20T04:00:00Z",
        talk::TalkStatus::Open,
        "Newer unread needle",
        Some(("Agent reply newer", "2026-10-20T04:01:00Z")),
    );
    let read_matching_search = seed_talk(
        "20261020-030000-aa03",
        "2026-10-20T03:00:00Z",
        talk::TalkStatus::Open,
        "Read matching needle",
        None,
    );
    let unread_open_older = seed_talk(
        "20261020-020000-aa04",
        "2026-10-20T02:00:00Z",
        talk::TalkStatus::Open,
        "Older unread plain",
        Some(("Agent reply older", "2026-10-20T02:01:00Z")),
    );
    // 17 closed talks: 16 load on page 1 (newest is unread), 1 oldest closed
    // unread talk stays behind talksNext to exercise on-demand paging.
    let unread_closed_loaded = seed_talk(
        "20261019-170000-cc17",
        "2026-10-19T17:00:00Z",
        talk::TalkStatus::Closed,
        "Closed unread loaded",
        Some(("Agent reply closed loaded", "2026-10-19T17:01:00Z")),
    );
    for n in 2..=16u32 {
        seed_talk(
            &format!("20261019-{n:02}0000-cc{n:02}"),
            &format!("2026-10-19T{n:02}:00:00Z"),
            talk::TalkStatus::Closed,
            &format!("Closed read {n}"),
            None,
        );
    }
    let unread_closed_unloaded = seed_talk(
        "20261019-010000-cc01",
        "2026-10-19T01:00:00Z",
        talk::TalkStatus::Closed,
        "Closed unread unloaded",
        Some(("Agent reply closed unloaded", "2026-10-19T01:01:00Z")),
    );

    let base = serve(
        &home,
        Queue::at(home.join("queue")),
        talks.clone(),
        home.join("runs"),
        &fx.repo,
    )
    .await;
    let mut browser = cdp::Browser::launch(&chrome)
        .await
        .unwrap_or_else(|e| panic!("could not start Chrome at {}: {e}", chrome.display()));
    let w = Duration::from_secs(30);

    // --- 1280px split view --------------------------------------------------
    let page = browser
        .open_page(&format!("{base}#/chat/{}", read_open.id), 1280, 900, false)
        .await
        .expect("open desktop");
    browser
        .wait_for(
            &page,
            "document.querySelectorAll('#talks-list a.card').length === 20 \
             && document.getElementById('talk-turns').textContent.includes('Read open readonlytoken') \
             && !document.getElementById('talks-older-state')?.hidden",
            w,
        )
        .await
        .expect("desktop initial load");

    // Verify default OFF state, tap target, hit-test, and zero overflow.
    let initial = browser
        .eval(
            &page,
            r#"(() => {
              const btn = document.getElementById('talks-unread-only');
              const r = btn.getBoundingClientRect();
              const pane = document.getElementById('view-talks');
              const hit = btn.contains(document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2));
              return {
                pressed: btn.getAttribute('aria-pressed'),
                height: r.height,
                width: r.width,
                tap: matchMedia('(min-width: 720px) and (pointer: fine)').matches ? 24 : 44,
                hit,
                count: document.getElementById('talks-count').textContent,
                emptyHidden: document.getElementById('talks-unread-empty').hidden,
                loadState: document.getElementById('talks-older-state').textContent,
                detailGap: innerWidth - document.getElementById('view-talk').getBoundingClientRect().right,
                paneOverflow: pane.scrollWidth > pane.clientWidth + 1,
                docOverflow: document.documentElement.scrollWidth > document.documentElement.clientWidth + 1,
              };
            })()"#,
        )
        .await
        .expect("read initial");
    // The conversation pane reaches the window's edge, scrollbar included.
    assert!(
        initial["detailGap"].as_f64().unwrap() <= 1.0,
        "blank beside the conversation: {initial}"
    );
    assert_eq!(initial["pressed"], "false", "{initial}");
    for side in ["height", "width"] {
        assert!(
            initial[side].as_f64() >= initial["tap"].as_f64(),
            "{initial}"
        );
    }
    assert_eq!(initial["hit"], true, "{initial}");
    assert_eq!(initial["count"], "4 conversations open", "{initial}");
    assert_eq!(initial["emptyHidden"], true, "{initial}");
    assert!(
        initial["loadState"]
            .as_str()
            .unwrap_or_default()
            .contains("Older conversations are available."),
        "{initial}"
    );
    assert_eq!(initial["paneOverflow"], false, "{initial}");
    assert_eq!(initial["docOverflow"], false, "{initial}");

    // Verify ON vs OFF visual + non-color distinction in both light and dark themes.
    let themes = browser
        .eval(
            &page,
            r#"(async () => {
              const btn = document.getElementById('talks-unread-only');
              const ind = btn.querySelector('.talks-unread-indicator');
              const wait = () => new Promise(r => setTimeout(r, 240));
              const read = () => {
                const bs = getComputedStyle(btn);
                const is = getComputedStyle(ind);
                const ks = getComputedStyle(ind, '::after');
                return {
                  bg: bs.backgroundColor,
                  border: bs.borderColor,
                  weight: bs.fontWeight,
                  shadow: bs.boxShadow,
                  trackBg: is.backgroundColor,
                  knobTransform: ks.transform,
                };
              };
              const prev = document.documentElement.dataset.theme || '';
              const out = {};
              for (const theme of ['light', 'dark']) {
                document.documentElement.dataset.theme = theme;
                await wait();
                const off = read();
                btn.click();
                await wait();
                const on = read();
                btn.click();
                await wait();
                out[theme] = { off, on };
              }
              if (prev) document.documentElement.dataset.theme = prev;
              else delete document.documentElement.dataset.theme;
              return out;
            })()"#,
        )
        .await
        .expect("theme probe");
    for theme in ["light", "dark"] {
        let off = &themes[theme]["off"];
        let on = &themes[theme]["on"];
        assert_ne!(off["bg"], on["bg"], "{theme}: bg should change: {themes}");
        assert_ne!(
            off["knobTransform"], on["knobTransform"],
            "{theme}: indicator thumb should move: {themes}"
        );
        assert_ne!(
            off["shadow"], on["shadow"],
            "{theme}: border emphasis should change: {themes}"
        );
    }

    // Turn ON while `read_open` is open in the right pane.
    browser
        .eval(
            &page,
            "document.getElementById('talks-unread-only').click(); true",
        )
        .await
        .expect("toggle on");
    let filtered = browser
        .eval(
            &page,
            r#"(() => ({
              pressed: document.getElementById('talks-unread-only').getAttribute('aria-pressed'),
              ids: [...document.querySelectorAll('#talks-list a.card')].map(a => a.dataset.talkId),
              count: document.getElementById('talks-count').textContent,
              loadState: document.getElementById('talks-older-state').textContent,
              hash: location.hash,
              detailHidden: document.getElementById('view-talk').hidden,
              detailText: document.getElementById('talk-turns').textContent,
            }))()"#,
        )
        .await
        .expect("read filtered");
    assert_eq!(filtered["pressed"], "true", "{filtered}");
    assert_eq!(
        filtered["ids"],
        serde_json::json!([
            unread_open_newer.id,
            unread_open_older.id,
            unread_closed_loaded.id
        ]),
        "{filtered}"
    );
    assert_eq!(
        filtered["count"], "3 unread conversations, older not loaded",
        "{filtered}"
    );
    assert!(
        filtered["loadState"]
            .as_str()
            .unwrap_or_default()
            .contains("Older conversations are not loaded yet"),
        "{filtered}"
    );
    assert_eq!(
        filtered["hash"],
        format!("#/chat/{}", read_open.id),
        "{filtered}"
    );
    assert_eq!(filtered["detailHidden"], false, "{filtered}");
    assert!(
        filtered["detailText"]
            .as_str()
            .unwrap_or_default()
            .contains("Read open readonlytoken"),
        "{filtered}"
    );

    // Search + Unread only composition ("needle" hits 1 unread + 1 read).
    browser
        .eval(
            &page,
            "(() => { const i = document.getElementById('talks-search-input'); \
             i.value = 'needle'; i.dispatchEvent(new Event('input', { bubbles: true })); return true; })()",
        )
        .await
        .expect("search needle");
    browser
        .wait_for(
            &page,
            "(document.getElementById('talks-search-status').textContent || '').includes('2 conversations match')",
            w,
        )
        .await
        .expect("search needle settled");
    let search_on = browser
        .eval(
            &page,
            r#"({
              ids: [...document.querySelectorAll('#talks-list a.card')].map(a => a.dataset.talkId),
              status: document.getElementById('talks-search-status').textContent,
              count: document.getElementById('talks-count').textContent,
            })"#,
        )
        .await
        .expect("read search on");
    assert_eq!(
        search_on["ids"],
        serde_json::json!([unread_open_newer.id]),
        "{search_on}"
    );
    assert!(
        search_on["status"]
            .as_str()
            .unwrap_or_default()
            .contains("1 hidden by the other filters or not loaded"),
        "{search_on}"
    );
    assert!(
        search_on["count"]
            .as_str()
            .unwrap_or_default()
            .starts_with("1 unread conversation"),
        "{search_on}"
    );

    // Toggle OFF during search -> both search matches appear.
    browser
        .eval(
            &page,
            "document.getElementById('talks-unread-only').click(); true",
        )
        .await
        .expect("toggle off during search");
    let search_off = browser
        .eval(
            &page,
            r#"({
              ids: [...document.querySelectorAll('#talks-list a.card')].map(a => a.dataset.talkId),
              status: document.getElementById('talks-search-status').textContent,
            })"#,
        )
        .await
        .expect("read search off");
    assert_eq!(
        search_off["ids"],
        serde_json::json!([unread_open_newer.id, read_matching_search.id]),
        "{search_off}"
    );
    assert!(
        !search_off["status"]
            .as_str()
            .unwrap_or_default()
            .contains("hidden"),
        "{search_off}"
    );

    // Toggle ON and search for a read-only term -> empty state while toggle remains visible.
    browser
        .eval(
            &page,
            "(() => { document.getElementById('talks-unread-only').click(); \
             const i = document.getElementById('talks-search-input'); \
             i.value = 'readonlytoken'; i.dispatchEvent(new Event('input', { bubbles: true })); return true; })()",
        )
        .await
        .expect("search readonlytoken");
    browser
        .wait_for(
            &page,
            "(document.getElementById('talks-search-status').textContent || '').includes('1 conversation matches')",
            w,
        )
        .await
        .expect("search readonlytoken settled");
    let search_zero = browser
        .eval(
            &page,
            r#"({
              cards: document.querySelectorAll('#talks-list a.card').length,
              emptyHidden: document.getElementById('talks-unread-empty').hidden,
              emptyText: document.getElementById('talks-unread-empty-text').textContent,
              toggleHidden: document.getElementById('talks-unread-only').hidden,
              pressed: document.getElementById('talks-unread-only').getAttribute('aria-pressed'),
            })"#,
        )
        .await
        .expect("read search zero");
    assert_eq!(search_zero["cards"], 0, "{search_zero}");
    assert_eq!(search_zero["emptyHidden"], false, "{search_zero}");
    assert_eq!(
        search_zero["emptyText"], "No unread conversations match this search.",
        "{search_zero}"
    );
    assert_eq!(search_zero["toggleHidden"], false, "{search_zero}");
    assert_eq!(search_zero["pressed"], "true", "{search_zero}");

    // Clear search and load older conversations while Unread only is ON.
    browser
        .eval(
            &page,
            "document.getElementById('talks-search-clear').click(); \
             document.querySelector('#talks-older-state button').click(); true",
        )
        .await
        .expect("clear search and load older");
    browser
        .wait_for(
            &page,
            &format!(
                "!!document.querySelector('#talks-list a[data-talk-id=\"{}\"]') \
                 && document.getElementById('talks-older-state').hidden",
                unread_closed_unloaded.id
            ),
            w,
        )
        .await
        .expect("older unread loaded");
    let after_older = browser
        .eval(
            &page,
            r#"({
              ids: [...document.querySelectorAll('#talks-list a.card')].map(a => a.dataset.talkId),
              count: document.getElementById('talks-count').textContent,
            })"#,
        )
        .await
        .expect("read after older");
    assert_eq!(
        after_older["ids"],
        serde_json::json!([
            unread_open_newer.id,
            unread_open_older.id,
            unread_closed_loaded.id,
            unread_closed_unloaded.id
        ]),
        "{after_older}"
    );
    assert_eq!(
        after_older["count"], "4 unread conversations",
        "{after_older}"
    );

    // Open an unread conversation -> individual mark-as-read removes it from the
    // filtered list while keeping it open in the detail pane.
    browser
        .eval(
            &page,
            &format!(
                "document.querySelector('#talks-list a[data-talk-id=\"{}\"]').click(); true",
                unread_open_newer.id
            ),
        )
        .await
        .expect("open unread_open_newer");
    browser
        .wait_for(
            &page,
            &format!(
                "document.getElementById('talk-turns').textContent.includes('Agent reply newer') \
                 && !document.querySelector('#talks-list a[data-talk-id=\"{}\"]')",
                unread_open_newer.id
            ),
            w,
        )
        .await
        .expect("marked read individually");
    let after_read_one = browser
        .eval(
            &page,
            r#"({
              ids: [...document.querySelectorAll('#talks-list a.card')].map(a => a.dataset.talkId),
              count: document.getElementById('talks-count').textContent,
              hash: location.hash,
              detailHidden: document.getElementById('view-talk').hidden,
            })"#,
        )
        .await
        .expect("read after individual mark-read");
    assert_eq!(
        after_read_one["ids"],
        serde_json::json!([
            unread_open_older.id,
            unread_closed_loaded.id,
            unread_closed_unloaded.id
        ]),
        "{after_read_one}"
    );
    assert_eq!(
        after_read_one["count"], "3 unread conversations",
        "{after_read_one}"
    );
    assert_eq!(
        after_read_one["hash"],
        format!("#/chat/{}", unread_open_newer.id),
        "{after_read_one}"
    );
    assert_eq!(after_read_one["detailHidden"], false, "{after_read_one}");

    // New incoming agent turn on `read_open` makes it reappear in sort order.
    read_open.turns.push(
        serde_json::from_value(serde_json::json!({
            "who": "agent",
            "body": "Fresh incoming reply",
            "at": "2026-10-20T06:00:00Z",
        }))
        .unwrap(),
    );
    talks.put(&mut read_open).unwrap();
    browser
        .wait_for(
            &page,
            &format!(
                "!!document.querySelector('#talks-list a[data-talk-id=\"{}\"]')",
                read_open.id
            ),
            w,
        )
        .await
        .expect("incoming unread appeared");
    let after_incoming = browser
        .eval(
            &page,
            "[...document.querySelectorAll('#talks-list a.card')].map(a => a.dataset.talkId)",
        )
        .await
        .expect("read after incoming");
    assert_eq!(
        after_incoming,
        serde_json::json!([
            read_open.id,
            unread_open_older.id,
            unread_closed_loaded.id,
            unread_closed_unloaded.id
        ]),
        "{after_incoming}"
    );

    // Mark all as read -> empty state appears, toggle stays usable, open chat stays open.
    browser
        .eval(
            &page,
            "document.getElementById('talks-mark-all-read').click(); true",
        )
        .await
        .expect("mark all read");
    browser
        .wait_for(
            &page,
            "document.querySelectorAll('#talks-list a.card').length === 0 \
             && !document.getElementById('talks-unread-empty').hidden",
            w,
        )
        .await
        .expect("all marked read");
    let after_mark_all = browser
        .eval(
            &page,
            r#"({
              count: document.getElementById('talks-count').textContent,
              emptyText: document.getElementById('talks-unread-empty-text').textContent,
              toggleHidden: document.getElementById('talks-unread-only').hidden,
              toggleDisabled: document.getElementById('talks-unread-only').disabled,
              pressed: document.getElementById('talks-unread-only').getAttribute('aria-pressed'),
              hash: location.hash,
              detailHidden: document.getElementById('view-talk').hidden,
            })"#,
        )
        .await
        .expect("read after mark all");
    assert_eq!(
        after_mark_all["count"], "0 unread conversations",
        "{after_mark_all}"
    );
    assert_eq!(
        after_mark_all["emptyText"], "No unread conversations.",
        "{after_mark_all}"
    );
    assert_eq!(after_mark_all["toggleHidden"], false, "{after_mark_all}");
    assert_eq!(after_mark_all["toggleDisabled"], false, "{after_mark_all}");
    assert_eq!(after_mark_all["pressed"], "true", "{after_mark_all}");
    assert_eq!(
        after_mark_all["hash"],
        format!("#/chat/{}", unread_open_newer.id),
        "{after_mark_all}"
    );
    assert_eq!(after_mark_all["detailHidden"], false, "{after_mark_all}");

    // Clearing the filter from zero unread works via both the empty-state button and the toggle.
    browser
        .eval(
            &page,
            "document.getElementById('talks-unread-clear').click(); true",
        )
        .await
        .expect("clear via empty button");
    let restored = browser
        .eval(
            &page,
            r#"({
              pressed: document.getElementById('talks-unread-only').getAttribute('aria-pressed'),
              cards: document.querySelectorAll('#talks-list a.card').length,
              emptyHidden: document.getElementById('talks-unread-empty').hidden,
              count: document.getElementById('talks-count').textContent,
            })"#,
        )
        .await
        .expect("read restored");
    assert_eq!(restored["pressed"], "false", "{restored}");
    assert_eq!(restored["cards"], 21, "{restored}");
    assert_eq!(restored["emptyHidden"], true, "{restored}");
    assert_eq!(restored["count"], "4 conversations open", "{restored}");

    browser
        .eval(
            &page,
            "document.getElementById('talks-unread-only').click(); \
             document.getElementById('talks-unread-only').click(); true",
        )
        .await
        .expect("toggle on and off at zero unread");
    assert_eq!(
        browser
            .eval(
                &page,
                "document.querySelectorAll('#talks-list a.card').length"
            )
            .await
            .unwrap(),
        21
    );
    let desktop_console = console_problems(&browser.take_events(&page.session));
    assert!(
        desktop_console.is_empty(),
        "desktop console: {desktop_console:?}"
    );
    browser.close_page(&page).await;

    // --- 390px mobile view --------------------------------------------------
    let mobile = browser
        .open_page(&format!("{base}#/chat"), 390, 844, true)
        .await
        .expect("open mobile");
    browser
        .wait_for(
            &mobile,
            "document.querySelectorAll('#talks-list a.card').length >= 20",
            w,
        )
        .await
        .expect("mobile initial load");
    // Reset read markers from the desktop test so mobile starts with unread chats.
    browser
        .eval(
            &mobile,
            "localStorage.removeItem('magi-talk-reads'); location.reload(); true",
        )
        .await
        .expect("reset mobile reads");
    browser
        .wait_for(
            &mobile,
            "document.querySelectorAll('#talks-list a.card[data-unread=\"1\"]').length === 4",
            w,
        )
        .await
        .expect("mobile unread ready");

    let mobile_off = browser
        .eval(
            &mobile,
            r#"(() => {
              const btn = document.getElementById('talks-unread-only');
              const r = btn.getBoundingClientRect();
              const pane = document.getElementById('view-talks');
              return {
                pressed: btn.getAttribute('aria-pressed'),
                height: r.height,
                width: r.width,
                hit: btn.contains(document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2)),
                paneOverflow: pane.scrollWidth > pane.clientWidth + 1,
                docOverflow: document.documentElement.scrollWidth > document.documentElement.clientWidth + 1,
              };
            })()"#,
        )
        .await
        .expect("read mobile off");
    assert_eq!(mobile_off["pressed"], "false", "{mobile_off}");
    assert!(
        mobile_off["height"].as_f64().unwrap() >= 44.0,
        "{mobile_off}"
    );
    assert!(
        mobile_off["width"].as_f64().unwrap() >= 44.0,
        "{mobile_off}"
    );
    assert_eq!(mobile_off["hit"], true, "{mobile_off}");
    assert_eq!(mobile_off["paneOverflow"], false, "{mobile_off}");
    assert_eq!(mobile_off["docOverflow"], false, "{mobile_off}");

    // Toggle ON on mobile, tap an unread conversation, go back, mark all read, toggle OFF.
    browser
        .eval(
            &mobile,
            "document.getElementById('talks-unread-only').click(); true",
        )
        .await
        .expect("mobile toggle on");
    let mobile_on = browser
        .eval(
            &mobile,
            r#"(() => {
              const pane = document.getElementById('view-talks');
              return {
                pressed: document.getElementById('talks-unread-only').getAttribute('aria-pressed'),
                cards: document.querySelectorAll('#talks-list a.card').length,
                paneOverflow: pane.scrollWidth > pane.clientWidth + 1,
                docOverflow: document.documentElement.scrollWidth > document.documentElement.clientWidth + 1,
              };
            })()"#,
        )
        .await
        .expect("read mobile on");
    assert_eq!(mobile_on["pressed"], "true", "{mobile_on}");
    assert_eq!(mobile_on["cards"], 4, "{mobile_on}");
    assert_eq!(mobile_on["paneOverflow"], false, "{mobile_on}");
    assert_eq!(mobile_on["docOverflow"], false, "{mobile_on}");

    browser
        .eval(
            &mobile,
            &format!(
                "document.querySelector('#talks-list a[data-talk-id=\"{}\"]').click(); true",
                unread_open_older.id
            ),
        )
        .await
        .expect("mobile open unread");
    browser
        .wait_for(
            &mobile,
            "!document.getElementById('view-talk').hidden \
             && document.getElementById('talk-turns').textContent.includes('Agent reply older')",
            w,
        )
        .await
        .expect("mobile detail opened");
    // Rendering the turns precedes the paint barrier that marks them read.
    // Stay on the conversation until that read is reflected in the list.
    browser
        .wait_for(
            &mobile,
            &format!(
                "document.querySelector('#talks-list a[data-talk-id=\"{}\"]') === null",
                unread_open_older.id
            ),
            w,
        )
        .await
        .expect("mobile conversation marked read");
    browser
        .eval(
            &mobile,
            "document.querySelector('#view-talk .back').click(); true",
        )
        .await
        .expect("mobile back");
    browser
        .wait_for(
            &mobile,
            "!document.getElementById('view-talks').hidden \
             && document.querySelectorAll('#talks-list a.card').length === 3",
            w,
        )
        .await
        .expect("mobile list updated after read");
    assert_eq!(
        browser
            .eval(
                &mobile,
                "document.getElementById('talks-unread-only').getAttribute('aria-pressed')"
            )
            .await
            .unwrap(),
        "true"
    );

    browser
        .eval(
            &mobile,
            "document.getElementById('talks-mark-all-read').click(); true",
        )
        .await
        .expect("mobile mark all read");
    browser
        .wait_for(
            &mobile,
            "document.querySelectorAll('#talks-list a.card').length === 0 \
             && !document.getElementById('talks-unread-empty').hidden",
            w,
        )
        .await
        .expect("mobile zero unread");
    let mobile_zero = browser
        .eval(
            &mobile,
            r#"(() => {
              const btn = document.getElementById('talks-unread-only');
              const r = btn.getBoundingClientRect();
              const pane = document.getElementById('view-talks');
              return {
                visible: r.width >= 44 && r.height >= 44,
                paneOverflow: pane.scrollWidth > pane.clientWidth + 1,
                docOverflow: document.documentElement.scrollWidth > document.documentElement.clientWidth + 1,
              };
            })()"#,
        )
        .await
        .expect("read mobile zero");
    assert_eq!(mobile_zero["visible"], true, "{mobile_zero}");
    assert_eq!(mobile_zero["paneOverflow"], false, "{mobile_zero}");
    assert_eq!(mobile_zero["docOverflow"], false, "{mobile_zero}");

    browser
        .eval(
            &mobile,
            "document.getElementById('talks-unread-only').click(); true",
        )
        .await
        .expect("mobile toggle off");
    browser
        .wait_for(
            &mobile,
            "document.querySelectorAll('#talks-list a.card').length === 21 \
             && document.getElementById('talks-unread-only').getAttribute('aria-pressed') === 'false'",
            w,
        )
        .await
        .expect("mobile restored");
    let mobile_console = console_problems(&browser.take_events(&mobile.session));
    assert!(
        mobile_console.is_empty(),
        "mobile console: {mobile_console:?}"
    );
    browser.close_page(&mobile).await;
}
