-- Warmstart v0.3.18 (user_version 101). Captured from sqlite_schema after
-- replaying src/daemon/db.ts migrations 1..101 against an empty database.

CREATE TABLE workers (
    id              text primary key,
    adapter_id      text not null,
    label           text not null,
    isolation_root  text not null,
    enabled         integer not null default 1,
    human_occupied  integer not null default 0,
    max_concurrent  integer not null default 1,
    identity_json   text,
    policy_json     text not null default '{}',
    created_at      integer not null,
    retired_at      integer,
    role text not null default 'both',
    health_json text,
    default_model text,
    default_effort text,
    default_models_json text,
    sort_order integer not null default 0,
    grading_model text,
    grading_enabled integer not null default 1,
    routable_models_json text,
    credits_json text,
    credits_intent_json text,
    grading_effort text,
    summarising_model text,
    unattended_authority text,
    model_classes_json text,
    model_efforts_json text,
    model_routes_json text,
    judgment_model text,
    judgment_effort text,
    summarising_effort text,
    outage_json text,
    pricing_override_json text,
    orchestrator_presets_json text);

CREATE TABLE quota_samples (
    id          integer primary key autoincrement,
    worker_id   text not null references workers(id) on delete cascade,
    window_id   text not null,
    label       text not null,
    percent     real not null,
    resets_at   integer,
    source      text not null,
    error       text,
    sampled_at  integer not null,
    window_group text,
    vendor_silent integer);

CREATE TABLE sessions (
    id                       text primary key,
    worker_id                text not null references workers(id) on delete cascade,
    adapter_id               text not null,
    transport                text not null,
    project_id               text,
    cwd                      text not null,
    model                    text,
    effort                   text,
    state                    text not null,
    pid                      integer,
    transcript_path          text,
    context_tokens           integer,
    -- The cache TTL runs from the request start, not from the response record. cost-model.md §1.
    last_request_started_at  integer,
    cache_expires_at         integer,
    tokens_since_compact     integer not null default 0,
    started_at               integer not null,
    closed_at                integer,
    purpose text not null default 'work',
    clock_move text,
    clock_move_at integer,
    clock_move_attempts integer not null default 0,
    clock_move_context integer,
    vendor_session_id text,
    current_branch text);

CREATE TABLE turns (
    id                     integer primary key autoincrement,
    session_id             text not null references sessions(id) on delete cascade,
    request_id             text,
    ts                     integer not null,
    request_started_at     integer,
    model                  text,
    effort                 text,
    git_branch             text,
    input_tokens           integer not null default 0,
    output_tokens          integer not null default 0,
    thinking_tokens        integer not null default 0,
    cache_read_tokens      integer not null default 0,
    cache_write_1h_tokens  integer not null default 0,
    cache_write_5m_tokens  integer not null default 0,
    context_tokens         integer,
    tokenizer              text,
    cost_model_id          text
  );

CREATE TABLE meta (key text primary key,
    value text not null);

CREATE TABLE projects (
    id            text primary key,
    name          text not null,
    root          text not null unique,
    vcs           text not null,
    config_json   text not null default '{}',
    config_path   text,
    created_at    integer not null,
    archived_at   integer,
    sort_order integer not null default 0,
    deleted_at integer);

CREATE TABLE tasks (
    id                text primary key,
    seq               integer not null unique,
    project_id        text references projects(id) on delete set null,
    title             text not null,
    status            text not null,
    priority          text not null default 'P2',
    created_by_json   text not null,
    parent_task_id    text references tasks(id) on delete set null,
    lineage_depth     integer not null default 0,
    assignee          text,
    assignee_hint     text,
    mandate_json      text not null,
    budget_json       text not null,
    not_before        integer,
    deadline          integer,
    requires_json     text not null default '[]',
    constraints_json  text not null default '{}',
    verification      text not null default 'auto',
    preemptible       integer not null default 1,
    est_tokens        integer,
    cancel_json       text,
    handoff_note      text,
    branch            text,
    deleted_at        integer,
    created_at        integer not null,
    updated_at        integer not null,
    objective_json text,
    kind text not null default 'work',
    hold_reason text,
    finish_policy text not null default 'inherit',
    finish_asked_at integer,
    session_sharing text not null default 'inherit',
    conflict_asked_at integer,
    completion_mode text not null default 'inherit',
    hold_until integer,
    quota_override_until integer,
    title_summary text,
    auto_compact text not null default 'inherit',
    resolve_retry_asked_at integer,
    landed_base_sha text,
    landed_head_sha text,
    quality_review_id text,
    quality_reviewer text,
    quality_review_score real,
    quality_review_at integer,
    quality_review_count integer not null default 0,
    landing_target text,
    child_defaults_json text,
    quota_preempt_json text,
    stats_excluded integer not null default 0,
    non_gradable integer not null default 0,
    branch_unit integer,
    debate_json text,
    workspace_mode text not null default 'inherit',
    land_after_turn text);

CREATE TABLE task_deps (
    task_id     text not null references tasks(id) on delete cascade,
    depends_on  text not null references tasks(id) on delete cascade,
    require text not null default 'completed',
    primary key (task_id, depends_on)
  );

CREATE TABLE task_messages (
    id        integer primary key autoincrement,
    task_id   text not null references tasks(id) on delete cascade,
    role      text not null,
    text      text not null,
    run_id    text,
    ts        integer not null,
    delivered_at integer,
    event text,
    detail text,
    queued integer not null default 0,
    sort_order integer);

CREATE TABLE runs (
    id                 text primary key,
    task_id            text references tasks(id) on delete set null,
    project_id         text,
    session_id         text,
    worker_id          text not null,
    started_at         integer not null,
    ended_at           integer,
    outcome            text,
    quota_unverified   integer not null default 0,
    input_tokens       integer not null default 0,
    output_tokens      integer not null default 0,
    cache_read_tokens  integer not null default 0,
    cache_write_tokens integer not null default 0,
    cost_model_id      text,
    note               text,
    objective_json text,
    quota_before_json text,
    quota_after_json text,
    started_warm integer,
    trunk_sha_before text,
    prompt text,
    adapter_id text,
    model text,
    plan_id text,
    plan_raw text,
    plan_source text,
    kind text not null default 'work',
    list_usd real,
    on_overage integer,
    overage_status text,
    activity_json text,
    trunk_dirty_before_json text,
    pricing_override_json text);

CREATE TABLE approvals (
    id                text primary key,
    session_id        text not null,
    run_id            text,
    task_id           text,
    project_id        text,
    origin            text not null,
    tool              text not null,
    target            text,
    summary           text not null,
    policy_result     text not null,
    matched_rule      text,
    asked_at          integer not null,
    deadline_at       integer,
    escalate_after_ms integer not null,
    answered_at       integer,
    answer            text,
    answered_by       text,
    escalated_at      integer
  );

CREATE TABLE approval_rules (
    id          text primary key,
    project_id  text,
    tool        text not null,
    pattern     text not null,
    effect      text not null,
    created_by  text not null,
    created_at  integer not null
  );

CREATE TABLE resources (
    id           text primary key,
    project_id   text references projects(id) on delete cascade,
    kind         text not null,
    label        text not null,
    capacity     integer not null,
    members_json text not null default '[]',
    meta_json    text not null default '{}'
  );

CREATE TABLE resource_claims (
    id           text primary key,
    resource_id  text not null references resources(id) on delete cascade,
    member       text,
    holder       text not null,
    amount       integer not null default 1,
    acquired_at  integer not null,
    released_at  integer
  );

CREATE TABLE rate_limit_samples (
    id          integer primary key autoincrement,
    worker_id   text not null,
    session_id  text,
    window_id   text not null,
    status      text not null,
    resets_at   integer,
    sampled_at  integer not null
  );

CREATE TABLE calibration (
    worker_id          text not null,
    model              text not null,
    tokenizer          text not null,
    tokens_per_percent real not null,
    samples            integer not null default 0,
    updated_at         integer not null,
    primary key (worker_id, model, tokenizer)
  );

CREATE TABLE clock_events (
    id               integer primary key autoincrement,
    session_id       text not null,
    move             text not null,
    reason           text not null,
    context_tokens   integer,
    expected_idle_ms integer,
    estimated_cost   integer,
    ts               integer not null
  );

CREATE TABLE consults (
    id              text primary key,
    kind            text not null,
    subject_id      text,
    status          text not null,          -- pending | answered | fallback | failed
    question        text not null,
    worker_id       text,
    session_id      text,
    answer_json     text,
    outcome         text,                   -- what was actually applied, in one line
    fallback_reason text,
    created_at      integer not null,
    started_at      integer,
    ended_at        integer,
    detail text);

CREATE TABLE chat_messages (
    id          integer primary key autoincrement,
    thread_id   text not null,
    role        text not null,              -- human | controller | system
    text        text not null,
    session_id  text,
    ts          integer not null
  );

CREATE TABLE settings (
    key        text primary key,
    value      text not null,
    updated_at integer not null
  );

CREATE TABLE loose_end_dismissals (
    id           text primary key,
    dismissed_at integer not null
  );

CREATE TABLE questions (
    id           text primary key,
    session_id   text not null,
    run_id       text,
    task_id      text,
    project_id   text,
    origin       text not null,
    kind         text not null,
    question     text not null,
    header       text,
    options_json text,
    asked_at     integer not null,
    deadline_at  integer,
    answered_at  integer,
    answer_json  text,
    answered_by  text,
    parked_at    integer,
    action_json text);

CREATE TABLE compactions (
    id          integer primary key autoincrement,
    session_id  text not null,
    task_id     text,
    trigger     text not null,
    reason      text,
    pre_tokens  integer,
    post_tokens integer,
    duration_ms integer,
    asked_at    integer,
    landed_at   integer,
    ts          integer not null
  );

CREATE TABLE attachments (
    id         text primary key,
    message_id integer references task_messages(id) on delete cascade,
    task_id    text    references tasks(id) on delete cascade,
    kind       text not null,
    media_type text not null,
    file       text not null,
    bytes      integer not null,
    width      integer,
    height     integer,
    created_at integer not null
  );

CREATE TABLE quality_reviews (
        id                 text primary key,
        task_id            text not null references tasks(id) on delete cascade,
        run_id             text not null,
        reviewer_worker_id text not null,
        reviewer_adapter   text not null,
        reviewer_model     text,
        subject_adapter    text not null,
        subject_model      text,
        mixed_authorship   integer not null default 0,
        authorship_json    text not null default '[]',
        base_sha           text,
        head_sha           text,
        diff_files         integer,
        diff_insertions    integer,
        diff_deletions     integer,
        diff_truncated     integer not null default 0,
        scores_json        text,
        composite          real,
        summary            text,
        notable_json       text not null default '[]',
        status             text not null,
        failure_reason     text,
        rubric_version     text not null,
        blinded            integer not null default 1,
        blinding_leak      integer not null default 0,
        created_at         integer not null,
        completed_at       integer
      );

CREATE TABLE spend_samples (
        id           integer primary key autoincrement,
        worker_id    text not null references workers(id) on delete cascade,
        meter_id     text not null,
        label        text not null,
        unit         text not null,
        balance      real,
        direction    text not null,
        usd_per_unit real,
        source       text not null,
        error        text,
        sampled_at   integer not null
      );

CREATE TABLE routing_decisions (
    id               text primary key,
    task_id          text,
    task_seq         integer,
    task_title       text not null,
    project_id       text,
    chosen_worker_id text,
    chosen_label     text,
    objective_json   text not null,
    weights_json     text not null,
    formulas_json    text not null,
    candidates_json  text not null,
    epsilon          real not null,
    basis            text not null,
    warm             integer not null default 0,
    decided_at       integer not null
  );

CREATE TABLE task_commits (
    task_id     text not null references tasks(id) on delete cascade,
    sha         text not null,
    subject     text,
    authored_at integer,
    target      text,
    recorded_at integer not null,
    source      text not null default 'landing',
    position integer,
    primary key (task_id, sha)
  );

CREATE TABLE manual_reviews (
        id               text primary key,
        task_id          text not null references tasks(id) on delete cascade,
        subject_adapter  text not null,
        subject_model    text,
        mixed_authorship integer not null default 0,
        score            integer not null check(score >= 0 and score <= 10),
        explanation      text not null,
        created_at       integer not null
      );

CREATE TABLE remote_config (
      key text primary key,
    value text not null,
    updated_at integer not null
    );

CREATE TABLE remote_projects (
      project_id text primary key,
    enabled integer not null,
    updated_at integer not null
    );

CREATE TABLE remote_devices (
      id text primary key,
    label text not null,
    token_hash text not null,
    created_at integer not null,
      last_seen_at integer,
    last_address text,
    revoked_at integer,
    kind text not null default 'phone');

CREATE TABLE remote_push_subscriptions (
      endpoint text primary key,
    device_id text not null, p256dh text not null,
    auth text not null,
      created_at integer not null
    );

CREATE TABLE task_deliveries (
    id                text primary key,
    task_id           text not null references tasks(id) on delete cascade,
    project_id        text not null references projects(id) on delete cascade,
    provider          text not null,
    url               text not null unique,
    target            text not null,
    branch            text not null,
    head_sha          text not null,
    state             text not null default 'open',
    merge_sha         text,
    observed_at       integer,
    observation_error text,
    reconciled_at     integer,
    created_at        integer not null,
    updated_at        integer not null,
    retire_blocked text);

CREATE TABLE delegations (
    id text primary key,
    task_id text not null references tasks(id),
    child_ids_json text not null,
    requested integer not null default 0,
    created_at integer not null,
    reported_at integer
  );

CREATE TABLE disowned_commits (
    task_id text not null references tasks(id) on delete cascade,
    sha text not null,
    reason text not null,
    disowned_at integer not null,
    primary key (task_id, sha)
  );

CREATE TABLE scratchpads (
    project_id text primary key references projects(id),
    path text not null,
    updated_at integer not null
  );

CREATE TABLE review_range_cache (
     task_id text primary key references tasks(id) on delete cascade,
     fingerprint text not null,
     ok integer not null,
     reason text not null,
     checked_at integer not null
   );

CREATE TABLE vcs_migrations (
      id text primary key,
      project_id text not null references projects(id) on delete cascade,
      from_vcs text not null check (from_vcs in ('git', 'jj')),
      to_vcs text not null check (to_vcs in ('git', 'jj')),
      status text not null check (status in ('completed', 'rolled_back')),
      started_at integer not null,
      finished_at integer not null,
      detail_json text not null
    );

CREATE TABLE delegation_brief_alarms (
      task_id text primary key references tasks(id) on delete cascade,
      enabled integer not null default 1,
      interval_minutes integer not null default 30,
      early_on_settle integer not null default 1,
      last_brief_at integer,
      next_brief_at integer not null,
      reported_settled_json text not null default '[]',
      created_at integer not null,
      updated_at integer not null
    );

CREATE INDEX quota_samples_worker_time on quota_samples(worker_id, sampled_at desc);

CREATE INDEX sessions_worker on sessions(worker_id, state);

CREATE UNIQUE INDEX turns_session_request on turns(session_id, request_id);

CREATE INDEX tasks_status on tasks(status, priority);

CREATE INDEX tasks_project on tasks(project_id);

CREATE INDEX tasks_parent on tasks(parent_task_id);

CREATE INDEX task_messages_task on task_messages(task_id, ts);

CREATE INDEX runs_task on runs(task_id, started_at desc);

CREATE INDEX runs_session on runs(session_id);

CREATE INDEX approvals_open on approvals(answered_at, asked_at);

CREATE INDEX approval_rules_lookup on approval_rules(project_id, tool);

CREATE INDEX resource_claims_open on resource_claims(resource_id, released_at);

CREATE INDEX rate_limit_worker on rate_limit_samples(worker_id, sampled_at desc);

CREATE INDEX clock_events_session on clock_events(session_id, ts desc);

CREATE INDEX consults_pending on consults(status, created_at);

CREATE INDEX consults_subject on consults(kind, subject_id, created_at desc);

CREATE INDEX chat_messages_thread on chat_messages(thread_id, ts);

CREATE UNIQUE INDEX quota_samples_reading
    on quota_samples(worker_id, window_id, sampled_at);

CREATE INDEX questions_open on questions(answered_at, asked_at);

CREATE INDEX questions_task on questions(task_id, asked_at desc);

CREATE INDEX runs_key on runs(adapter_id, model, outcome, started_at desc);

CREATE INDEX compactions_task on compactions(task_id, ts desc);

CREATE INDEX compactions_session on compactions(session_id, ts desc);

CREATE INDEX questions_run on questions(run_id);

CREATE INDEX approvals_run on approvals(run_id);

CREATE INDEX attachments_message on attachments(message_id);

CREATE INDEX attachments_task on attachments(task_id);

CREATE INDEX quality_reviews_task on quality_reviews(task_id, created_at desc);

CREATE INDEX spend_samples_worker_time
        on spend_samples(worker_id, sampled_at desc);

CREATE INDEX routing_decisions_time on routing_decisions(decided_at desc);

CREATE INDEX task_commits_task on task_commits(task_id, authored_at);

CREATE INDEX task_commits_sha on task_commits(sha);

CREATE INDEX manual_reviews_task on manual_reviews(task_id, created_at desc);

CREATE INDEX remote_push_device on remote_push_subscriptions(device_id);

CREATE INDEX runs_worker on runs(worker_id, kind, outcome, started_at desc);

CREATE INDEX task_deliveries_pending
    on task_deliveries(state, reconciled_at, observed_at);

CREATE INDEX tasks_review_queue on tasks(status, updated_at desc)
        where deleted_at is null;

CREATE INDEX delegations_task on delegations(task_id);

CREATE INDEX vcs_migrations_project on vcs_migrations (project_id, finished_at desc);

CREATE INDEX delegation_brief_alarms_due on delegation_brief_alarms (enabled, next_brief_at);
