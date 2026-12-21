use super::*;

const BLOCK_LOCAL: &str = "block:00000000-0000-0000-0000-000000301fae";
const BLOCK_REMOTE: &str = "block:00000000-0000-0000-0000-000000afe7cc";
const MESSAGE_ID: &str = "msg_1234567890abcdef";
const TRACE: &str = "ZYNK_HEADER_TEST_20261221";
const HOME: &str = "/home/user";
const COMPACT_FIELDS: &[HeaderField] = &[
    HeaderField::To,
    HeaderField::Type,
    HeaderField::Id,
    HeaderField::Trace,
];

fn record(trace: Option<&str>) -> PersistedSend {
    PersistedSend {
        message_id: MESSAGE_ID.into(),
        conversation_id: "conv_1234567890abcd".into(),
        conversation_seq: 7,
        body_hash: "hash".into(),
        runtime_session_id: "instance".into(),
        socket_namespace: "fixture".into(),
        trace_id: trace.map(str::to_owned),
    }
}

fn rex_party(host: &str, block: &str, cwd: Option<&str>) -> Party {
    Party {
        agent: Some("claude".into()),
        pane: Some(format!("{host}/rex/{block}")),
        host: Some(host.into()),
        backend: Some("rex".into()),
        endpoint: Some(block.into()),
        cwd: cwd.map(str::to_owned),
        ..Party::default()
    }
}

struct Parties {
    from: Party,
    to: Party,
    labels: HeaderLabels<'static>,
}

impl Parties {
    fn local() -> Self {
        Self {
            from: rex_party("host-local", BLOCK_LOCAL, Some("/home/user/project")),
            to: rex_party("host-local", BLOCK_LOCAL, Some("/owned/target")),
            labels: HeaderLabels {
                from: Some("sysadmin"),
                to: Some("sysadmin"),
                ..Default::default()
            },
        }
    }

    fn linked() -> Self {
        let mut pair = Self::local();
        pair.from = rex_party("host-peer", BLOCK_REMOTE, Some("/home/user/project"));
        pair.labels.from = Some("reviewer");
        pair.labels.hosts = Some(("macmini", "void"));
        pair.labels.remote_address = Some("macmini::afe7cc");
        pair
    }

    fn render(&self, config: &HeaderConfig, kind: Option<&str>, trace: Option<&str>) -> String {
        render_message_header_with_labels(
            &self.from,
            &self.to,
            &record(trace),
            kind,
            config,
            Some(HOME),
            self.labels,
        )
    }

    fn compact(&self, fields: &[HeaderField], kind: Option<&str>, trace: Option<&str>) -> String {
        self.render(
            &HeaderConfig {
                style: HeaderStyle::Compact,
                fields: fields.to_vec(),
            },
            kind,
            trace,
        )
    }
}

fn interior(line: &str) -> &str {
    line.strip_prefix("│ ")
        .and_then(|line| line.strip_suffix(" │"))
        .expect("closed interior row")
        .trim_end_matches(' ')
}

fn assert_box(header: &str, width: usize) {
    let mut lines = header.lines();
    let title = lines.next().unwrap();
    assert!(
        title.starts_with("╭─ zynk ") && title.ends_with("─╮"),
        "{title}"
    );
    assert_eq!(display_width(title), width, "{header}");
    let bottom = lines.next_back().unwrap();
    assert_eq!(bottom, format!("╰{}╯", "─".repeat(width - 2)));
    for row in lines {
        interior(row);
        assert_eq!(display_width(row), width, "{header}");
    }
}

#[test]
fn compact_local_and_cross_host_goldens() {
    assert_eq!(
        Parties::local().compact(COMPACT_FIELDS, Some("status"), Some(TRACE)),
        "── zynk · status │ claude sysadmin (301fae) → claude sysadmin (301fae) · trace: ZYNK_HEADER_TEST_20261221 · id: msg_1234567890abcdef"
    );
    assert_eq!(
        Parties::linked().compact(COMPACT_FIELDS, Some("request"), Some(TRACE)),
        "── zynk · request │ claude reviewer (macmini::afe7cc) → claude sysadmin (301fae) │ macmini → void · trace: ZYNK_HEADER_TEST_20261221 · id: msg_1234567890abcdef"
    );
}

#[test]
fn compact_absent_type_goldens() {
    for kind in [None, Some(""), Some("-")] {
        assert_eq!(
            Parties::local().compact(COMPACT_FIELDS, kind, Some(TRACE)),
            "── zynk │ claude sysadmin (301fae) → claude sysadmin (301fae) · trace: ZYNK_HEADER_TEST_20261221 · id: msg_1234567890abcdef"
        );
        assert_eq!(
            Parties::linked().compact(COMPACT_FIELDS, kind, Some(TRACE)),
            "── zynk │ claude reviewer (macmini::afe7cc) → claude sysadmin (301fae) │ macmini → void · trace: ZYNK_HEADER_TEST_20261221 · id: msg_1234567890abcdef"
        );
        assert_eq!(
            Parties::local().compact(COMPACT_FIELDS, kind, None),
            "── zynk │ claude sysadmin (301fae) → claude sysadmin (301fae) · id: msg_1234567890abcdef"
        );
    }
}

#[test]
fn compact_optional_order_prefix_and_reserved_id() {
    let fields = [
        HeaderField::Note,
        HeaderField::Id,
        HeaderField::Trace,
        HeaderField::Cwd,
        HeaderField::To,
        HeaderField::Reply,
        HeaderField::Conversation,
    ];
    assert_eq!(
        Parties::linked().compact(&fields, Some("review"), Some(TRACE)),
        concat!(
            "── zynk · review │ claude reviewer (macmini::afe7cc) → claude sysadmin (301fae)",
            " │ macmini → void · note: header is for agent awareness; not receipt proof",
            " · trace: ZYNK_HEADER_TEST_20261221 · cwd: ~/project → /owned/target",
            " · reply: zynk reply macmini::afe7cc -- \"<your response>\"",
            " · conv: conv_1234567890abcd#7 · id: msg_1234567890abcdef",
        )
    );
}

#[test]
fn compact_omission_matrix_keeps_one_line() {
    for linked in [false, true] {
        let mut pair = if linked {
            Parties::linked()
        } else {
            Parties::local()
        };
        pair.from.agent = None;
        for kind in [None, Some("status")] {
            for trace in [None, Some(TRACE)] {
                for to_selected in [false, true] {
                    let mut fields = vec![HeaderField::Trace];
                    if to_selected {
                        fields.push(HeaderField::To);
                    }
                    let line = pair.compact(&fields, kind, trace);
                    let (head, rest) = line
                        .split_once(" │ ")
                        .unwrap_or_else(|| panic!("missing compact separator: {line}"));
                    assert_eq!(
                        head,
                        if kind.is_some() {
                            "── zynk · status"
                        } else {
                            "── zynk"
                        }
                    );
                    assert!(rest.starts_with("non-agent "), "{line}");
                    assert_eq!(
                        rest.contains(" → claude sysadmin (301fae)"),
                        to_selected,
                        "{line}"
                    );
                    assert_eq!(rest.contains(" │ macmini → void"), linked, "{line}");
                    assert_eq!(rest.contains(" · trace: "), trace.is_some(), "{line}");
                    assert!(rest.ends_with(" · id: msg_1234567890abcdef"), "{line}");
                    assert_eq!(line.lines().count(), 1, "{line}");
                    assert!(!line.contains("· ·") && !line.contains("│ │"), "{line}");
                }
            }
        }
    }
}

#[test]
fn compact_cwd_pair_uses_only_visible_parties() {
    for (source, target, to_selected, cwd) in [
        (Some("/s"), Some("/d"), true, " · cwd: /s → /d"),
        (None, Some("/d"), true, " · cwd: - → /d"),
        (Some("/s"), None, true, " · cwd: /s → -"),
        (None, Some(""), true, ""),
        (Some("/s"), Some("/d"), false, " · cwd: /s"),
        (Some(""), Some("/d"), false, ""),
    ] {
        let mut pair = Parties::local();
        pair.from.cwd = source.map(str::to_owned);
        pair.to.cwd = target.map(str::to_owned);
        let mut fields = vec![HeaderField::Cwd];
        let parties = if to_selected {
            fields.push(HeaderField::To);
            "claude sysadmin (301fae) → claude sysadmin (301fae)"
        } else {
            "claude sysadmin (301fae)"
        };
        assert_eq!(
            pair.compact(&fields, None, None),
            format!("── zynk │ {parties}{cwd} · id: {MESSAGE_ID}")
        );
    }
}

#[test]
fn full_local_and_cross_host_goldens() {
    let config = HeaderConfig::default();
    assert_eq!(
        Parties::local().render(&config, Some("status"), Some(TRACE)),
        concat!(
            "╭─ zynk · status ─────────────────────────────────────╮\n",
            "│ from:  claude sysadmin (301fae)  cwd: ~/project     │\n",
            "│ to:    claude sysadmin (301fae)  cwd: /owned/target │\n",
            "│ id:    msg_1234567890abcdef                         │\n",
            "│ conv:  conv_1234567890abcd#7                        │\n",
            "│ trace: ZYNK_HEADER_TEST_20261221                    │\n",
            "╰─────────────────────────────────────────────────────╯",
        )
    );
    assert_eq!(
        Parties::linked().render(&config, Some("request"), Some(TRACE)),
        concat!(
            "╭─ zynk · request · macmini → void ────────────────────────╮\n",
            "│ from:  claude reviewer (macmini::afe7cc)  cwd: ~/project │\n",
            "│ to:    claude sysadmin (301fae)  cwd: /owned/target      │\n",
            "│ id:    msg_1234567890abcdef                              │\n",
            "│ conv:  conv_1234567890abcd#7                             │\n",
            "│ trace: ZYNK_HEADER_TEST_20261221                         │\n",
            "╰──────────────────────────────────────────────────────────╯",
        )
    );
}

#[test]
fn full_missing_type_and_trace_and_configured_rows() {
    let config = HeaderConfig {
        style: HeaderStyle::Full,
        fields: vec![
            HeaderField::Trace,
            HeaderField::Id,
            HeaderField::Reply,
            HeaderField::Cwd,
            HeaderField::Type,
            HeaderField::Conversation,
            HeaderField::Note,
        ],
    };
    let expected_rows = [
        "from:  claude reviewer (macmini::afe7cc)",
        "id:    msg_1234567890abcdef",
        "reply: zynk reply macmini::afe7cc -- \"<your response>\"",
        "cwd:   to /owned/target",
        "conv:  conv_1234567890abcd#7",
        "note:  header is for agent awareness; not receipt proof",
    ];
    let mut pair = Parties::linked();
    pair.from.cwd = Some(String::new());
    for kind in [None, Some(""), Some("-")] {
        let full = pair.render(&config, kind, None);
        assert!(full.starts_with("╭─ zynk · macmini → void ─"), "{full}");
        assert_eq!(
            full.lines()
                .skip(1)
                .take(expected_rows.len())
                .map(interior)
                .collect::<Vec<_>>(),
            expected_rows
        );
        assert_eq!(full.lines().count(), expected_rows.len() + 2);
    }
    pair.to.cwd = None;
    assert!(!pair.render(&config, None, None).contains("cwd:"));
    let local = Parties::local();
    assert!(local.render(&config, None, None).starts_with("╭─ zynk ─"));
    let mut without_type = config;
    without_type
        .fields
        .retain(|field| *field != HeaderField::Type);
    assert!(pair
        .render(&without_type, Some("review"), None)
        .starts_with("╭─ zynk · macmini → void ─"));
}

fn cwd_samples() -> (Party, Party) {
    (
        Party {
            agent: Some("claude".into()),
            pane: Some("implementer (7cbef4)".into()),
            ..Default::default()
        },
        Party {
            agent: Some("agy".into()),
            pane: Some("c742-swarm-fold (aae05c)".into()),
            ..Default::default()
        },
    )
}

#[test]
fn full_absent_cwd_shrinks_to_39_columns() {
    let (mut from, mut to) = cwd_samples();
    to.cwd = Some(String::new());
    let fixture = PersistedSend {
        message_id: "msg_1111222233334444".into(),
        conversation_id: "conv_11112222333344".into(),
        conversation_seq: 1,
        ..record(Some("PROJECT_742_IMPL_20261217"))
    };
    let expected = concat!(
        "╭─ zynk · request ────────────────────╮\n",
        "│ from:  claude implementer (7cbef4)  │\n",
        "│ to:    agy c742-swarm-fold (aae05c) │\n",
        "│ id:    msg_1111222233334444         │\n",
        "│ conv:  conv_11112222333344#1        │\n",
        "│ trace: PROJECT_742_IMPL_20261217    │\n",
        "╰─────────────────────────────────────╯",
    );
    for _ in 0..2 {
        let header = render_message_header(
            &from,
            &to,
            &fixture,
            Some("request"),
            &HeaderConfig::default(),
            None,
        );
        assert_eq!(header, expected);
        assert_box(&header, 39);
        std::mem::swap(&mut from.cwd, &mut to.cwd);
    }
}

#[test]
fn full_cwd_preview_at_76_columns() {
    let (mut from, mut to) = cwd_samples();
    from.cwd = Some("/home/user/workspace/project".into());
    to.cwd = Some("/home/user/workspace/project/.worktrees/fix/514-api-timeouts".into());
    let config = HeaderConfig {
        style: HeaderStyle::Full,
        fields: vec![HeaderField::To, HeaderField::Cwd, HeaderField::Type],
    };
    let header = HeaderText::new(
        &from,
        &to,
        &record(None),
        Some("request"),
        &config,
        Some(HOME),
        HeaderLabels::default(),
    )
    .full(76);
    assert_eq!(
        header,
        concat!(
            "╭─ zynk · request ─────────────────────────────────────────────────────────╮\n",
            "│ from:  claude implementer (7cbef4)  cwd: ~/workspace/project             │\n",
            "│ to:    agy c742-swarm-fold (aae05c)  cwd: ~/worksp…/fix/514-api-timeouts │\n",
            "╰──────────────────────────────────────────────────────────────────────────╯",
        )
    );
    assert_box(&header, 76);
}

fn target_cwd_at(path: &str, available: usize) -> String {
    let (from, mut to) = cwd_samples();
    to.cwd = Some(path.into());
    render_header(
        &from,
        &to,
        &record(None),
        Some("request"),
        HeaderOptions {
            max_width: 42 + available + 4,
            verbose: false,
        },
        None,
    )
}

fn target_row(box_text: &str) -> &str {
    interior(
        box_text
            .lines()
            .find(|line| line.starts_with("│ to:"))
            .unwrap(),
    )
}

#[test]
fn full_cwd_fits_the_three_operator_shapes() {
    let long = "~/workspace/project/.worktrees/fix/742-logout-push-subscription";
    for (path, available, expected) in [
        (
            long,
            54,
            "~/workspace/project/…/fix/742-logout-push-subscription",
        ),
        (long, 30, "…/742-logout-push-subscription"),
        (
            "~/workspace/project/.worktrees/fix/514-api-timeouts",
            30,
            "~/worksp…/fix/514-api-timeouts",
        ),
        ("/root/abcdefghijklmno", 10, "/root…lmno"),
    ] {
        let header = target_cwd_at(path, available);
        assert_eq!(
            target_row(&header),
            format!("to:    agy c742-swarm-fold (aae05c)  cwd: {expected}")
        );
        assert_box(&header, 42 + available + 4);
    }
    let fits = target_cwd_at("/root/leaf", 20);
    assert_eq!(
        target_row(&fits),
        "to:    agy c742-swarm-fold (aae05c)  cwd: /root/leaf"
    );
    assert_box(&fits, 42 + 10 + 4);
}

#[test]
fn full_cjk_cwd_respects_the_column_boundary() {
    let header = target_cwd_at("/ab界界xy/p/end", 13);
    assert_eq!(
        target_row(&header),
        "to:    agy c742-swarm-fold (aae05c)  cwd: /ab界…/p/end"
    );
    assert_box(&header, 59);
}

#[test]
fn full_cwd_keeps_a_multibyte_character_whole_at_the_boundary() {
    let header = target_cwd_at("/abééyyyy/p/end", 11);
    assert_eq!(
        target_row(&header),
        "to:    agy c742-swarm-fold (aae05c)  cwd: /abé…/p/end"
    );
    assert_box(&header, 57);
}

#[test]
fn full_cwd_zero_and_one_available_columns_fit_the_whole_row() {
    for (available, expected) in [
        (0, "to:    agy c742-swarm…d: /an/overlong/leaf"),
        (1, "to:    agy c742-swarm…wd: /an/overlong/leaf"),
    ] {
        let header = target_cwd_at("/an/overlong/leaf", available);
        assert_eq!(target_row(&header), expected);
        assert_box(&header, 42 + available + 4);
    }
}

#[test]
fn full_remote_wrap_keeps_the_address_and_fits_the_split_cwd() {
    let host = "a".repeat(128);
    let address = format!("{host}/rex/{BLOCK_REMOTE}");
    let mut pair = Parties::linked();
    pair.from = rex_party(
        &host,
        BLOCK_REMOTE,
        Some(&format!("/owned/{}/fix/leaf", "x".repeat(250))),
    );
    pair.labels.hosts = None;
    pair.labels.remote_address = None;
    for label in [Some("reviewer"), None] {
        pair.labels.from = label;
        for reply in [false, true] {
            let mut fields = vec![HeaderField::Cwd, HeaderField::To];
            if reply {
                fields.push(HeaderField::Reply);
            }
            let header = pair.render(
                &HeaderConfig {
                    style: HeaderStyle::Full,
                    fields,
                },
                None,
                None,
            );
            let continuation = if label.is_some() {
                format!("  ({address})")
            } else {
                format!("  {address}")
            };
            let width = 4
                + address.len()
                + if reply {
                    7
                } else if label.is_some() {
                    4
                } else {
                    2
                };
            let rows: Vec<_> = header
                .lines()
                .skip(1)
                .take_while(|line| line.starts_with('│'))
                .map(interior)
                .collect();
            assert_eq!(rows[1], continuation);
            assert!(rows[0].starts_with("from:  claude"), "{rows:?}");
            assert!(
                rows[2].starts_with("cwd:   from /owned/") && rows[2].ends_with("…/fix/leaf"),
                "{rows:?}"
            );
            assert_eq!(header.matches(&address).count(), if reply { 2 } else { 1 });
            if reply {
                assert_eq!(rows.last().unwrap(), &format!("reply: {address}"));
            }
            assert_box(&header, width);
        }
    }
}

#[test]
fn full_named_address_at_reply_limit_does_not_widen_box() {
    let pair = Parties::linked();
    let name = "n".repeat(81);
    let address = checked_named_reply_address(&name, "afe7cc").unwrap();
    let continuation = format!("  ({address})");
    let mut config = HeaderConfig::default();
    config.fields.push(HeaderField::Reply);
    let header = render_message_header_with_labels(
        &pair.from,
        &pair.to,
        &record(None),
        None,
        &config,
        None,
        HeaderLabels {
            remote_address: Some(&address),
            ..pair.labels
        },
    );
    assert!(header
        .lines()
        .filter(|line| line.starts_with('│'))
        .map(interior)
        .any(|row| row == continuation));
    assert_eq!(header.matches(&address).count(), 2);
    assert_box(&header, 100);
}

#[test]
fn full_long_type_clips_before_the_hosts() {
    let config = HeaderConfig::default();
    let kind = "review".repeat(80);
    for (pair, tail) in [
        (Parties::local(), "… ─╮"),
        (Parties::linked(), "… · macmini → void ─╮"),
    ] {
        let header = pair.render(&config, Some(&kind), None);
        let top = header.lines().next().unwrap();
        assert!(
            top.starts_with("╭─ zynk · review") && top.ends_with(tail),
            "{top}"
        );
        assert_box(&header, 100);
    }
}

#[test]
fn full_title_clips_each_long_canonical_host_within_the_address_cap() {
    let source = format!("source-{}-last", "a".repeat(116));
    let target = format!("target-{}-last", "b".repeat(116));
    let mut pair = Parties::linked();
    pair.from = rex_party(&source, BLOCK_REMOTE, None);
    pair.to = rex_party(&target, BLOCK_LOCAL, None);
    pair.labels.hosts = None;
    pair.labels.remote_address = None;
    let kind = "type".repeat(130);
    let header = pair.render(&HeaderConfig::default(), Some(&kind), None);
    let top = header.lines().next().unwrap();
    assert!(top.starts_with("╭─ zynk · … · source-"), "{top}");
    assert!(
        top.contains("-last → target-") && top.ends_with("-last ─╮"),
        "{top}"
    );
    assert_eq!(top.matches('…').count(), 3);
    let address = format!("{source}/rex/{BLOCK_REMOTE}");
    assert_eq!(header.matches(&address).count(), 1);
    assert_box(&header, address.len() + 4 + 4);
}

#[test]
fn full_title_fits_the_short_host_whole_beside_a_long_host() {
    let long = format!("source-{}-last", "a".repeat(116));
    let pair = Parties::linked();
    let header = render_message_header_with_labels(
        &pair.from,
        &pair.to,
        &record(None),
        Some("review"),
        &HeaderConfig::default(),
        None,
        HeaderLabels {
            hosts: Some((&long, "void")),
            ..pair.labels
        },
    );
    let top = header.lines().next().unwrap();
    assert!(
        top.starts_with("╭─ zynk · … · source-") && top.ends_with("-last → void ─╮"),
        "{top}"
    );
    assert_box(&header, 100);
}

#[test]
fn full_title_floor_and_metadata_escaping_use_display_columns() {
    let pair = Parties {
        from: Party {
            agent: Some("pi".into()),
            ..Default::default()
        },
        to: Party::default(),
        labels: HeaderLabels::default(),
    };
    let config = HeaderConfig {
        style: HeaderStyle::Full,
        fields: vec![HeaderField::Type],
    };
    let header = pair.render(&config, Some("wide界\u{202e}\n"), None);
    let title = r"zynk · wide界\u{202e}\n";
    assert_eq!(header.lines().next().unwrap(), format!("╭─ {title} ─╮"));
    assert_eq!(header.lines().count(), 3);
    assert_box(&header, display_width(title) + 6);
}

const VS16: &str = "©\u{fe0f}";
const FAMILY: &str = "👨\u{200d}👩\u{200d}👧";
const KEYCAP: &str = "1\u{fe0f}\u{20e3}";

fn assert_bounded_box(header: &str, cap: usize) {
    let widths: Vec<_> = header.lines().map(display_width).collect();
    let width = widths[0];
    assert!(
        width <= cap && widths.iter().all(|row| *row == width),
        "box row widths {widths:?} exceed the cap {cap} or differ"
    );
    let title = header
        .lines()
        .next()
        .unwrap()
        .strip_prefix("╭─ ")
        .unwrap()
        .strip_suffix('╮')
        .unwrap()
        .trim_end_matches('─')
        .strip_suffix(' ')
        .unwrap();
    assert!(display_width(title) <= cap - 6, "{title}");
    assert_box(header, width);
}

#[test]
fn unicode_full_long_type_fits_default_title() {
    let kind = VS16.repeat(60);
    assert_eq!(display_width(VS16), 2);
    let header = Parties::local().render(&HeaderConfig::default(), Some(&kind), None);
    assert_bounded_box(&header, DEFAULT_HEADER_MAX_WIDTH);
}

#[test]
fn unicode_full_cross_host_fits_both_host_shares_and_type() {
    let cap = DEFAULT_HEADER_MAX_WIDTH;
    let config = HeaderConfig::default();
    let pair = Parties::linked();
    for token in [VS16, FAMILY, KEYCAP] {
        let repeated = token.repeat(60);
        let source = format!("source-{repeated}-last");
        let destination = format!("target-{repeated}-last");
        let stored = record(None);
        let header = HeaderText::new(
            &pair.from,
            &pair.to,
            &stored,
            Some(&repeated),
            &config,
            None,
            HeaderLabels {
                hosts: Some((&source, &destination)),
                ..pair.labels
            },
        );
        let title = header.full_title(cap - 6);
        assert!(display_width(&title) <= cap - 6, "{title}");
        let (kind, hop) = title
            .strip_prefix("zynk · ")
            .unwrap()
            .split_once(" · ")
            .unwrap();
        let (source, destination) = hop.split_once(" → ").unwrap();
        assert!(
            source.starts_with("source-") && destination.starts_with("target-"),
            "{title}"
        );
        assert!(
            source.ends_with("-last") && destination.ends_with("-last"),
            "{title}"
        );
        assert!(
            display_width(source) <= 40 && display_width(destination) <= 40,
            "{title}"
        );
        assert!(
            display_width(kind) <= cap - 6 - 10 - display_width(hop),
            "{title}"
        );
        assert_bounded_box(&header.full(cap), cap);
    }
}

fn assert_vs16_cwd_rows(pair: &mut Parties, prefix: &str) {
    let cap = DEFAULT_HEADER_MAX_WIDTH;
    let available = cap - 4 - display_width(prefix);
    let exact = format!("/aaaaaaa❤\u{fe0f}{}/fix/leaf", "x".repeat(140));
    let suffix = "/fix/❤\u{fe0f}leaf";
    let boundary = format!(
        "/{}❤\u{fe0f}{}{suffix}",
        "a".repeat(available - display_width(suffix) - 3),
        "x".repeat(140)
    );
    for (path, kept) in [(exact, "/fix/leaf"), (boundary, suffix)] {
        pair.from.cwd = Some(path);
        let header = pair.render(&HeaderConfig::default(), Some("request"), None);
        assert_bounded_box(&header, cap);
        let row = header
            .lines()
            .filter(|line| line.starts_with('│'))
            .map(interior)
            .find(|row| row.starts_with(prefix))
            .unwrap();
        assert!(row.ends_with(kept), "{row}");
        assert!(row.contains('…'), "{row}");
        assert!(display_width(row) <= cap - 4, "{row}");
    }
}

#[test]
fn unicode_full_cwd_inline_keeps_equal_row_widths() {
    assert_vs16_cwd_rows(
        &mut Parties::local(),
        "from:  claude sysadmin (301fae)  cwd: ",
    );
}

#[test]
fn unicode_full_cwd_split_keeps_equal_row_widths() {
    assert_vs16_cwd_rows(&mut Parties::linked(), "cwd:   from ");
}

#[test]
fn unicode_full_vs16_party_labels_fit_with_a_canonical_address() {
    let label = format!("reviewer-{}-last", VS16.repeat(100));
    let host = "a".repeat(128);
    let address = format!("{host}/rex/{BLOCK_REMOTE}");
    let mut config = HeaderConfig::default();
    config.fields.push(HeaderField::Reply);
    let mut local = Parties::local();
    local.from.cwd = None;
    let mut linked = Parties::linked();
    linked.from = rex_party(&host, BLOCK_REMOTE, None);
    for (pair, remote_address, cap) in [
        (local, None, DEFAULT_HEADER_MAX_WIDTH),
        (linked, Some(address.as_str()), display_width(&address) + 11),
    ] {
        let full = render_message_header_with_labels(
            &pair.from,
            &pair.to,
            &record(None),
            None,
            &config,
            None,
            HeaderLabels {
                from: Some(&label),
                remote_address,
                ..pair.labels
            },
        );
        assert_bounded_box(&full, cap);
        if let Some(address) = remote_address {
            for row in [format!("  ({address})"), format!("reply: {address}")] {
                assert!(full
                    .lines()
                    .filter(|line| line.starts_with('│'))
                    .map(interior)
                    .any(|actual| actual == row));
            }
            assert_eq!(full.matches(address).count(), 2);
        }
    }
}

#[test]
fn unicode_clips_fit_every_composed_width() {
    let path = format!("/aaaaaaa❤\u{fe0f}{}/fix/❤\u{fe0f}leaf", "x".repeat(140));
    let suffix = "/fix/❤\u{fe0f}leaf";
    let suffix_budget = display_width(suffix) + 1;
    assert_eq!(truncate_cwd(&path, suffix_budget), format!("…{suffix}"));
    assert!(truncate_cwd(&path, suffix_budget - 1).ends_with("/❤\u{fe0f}leaf"));

    for budget in [54, 30, 2, 1, 0] {
        let sequence = VS16.repeat(80);
        for (clip, value) in [
            ("tail", truncate_tail(&sequence, budget)),
            ("middle", truncate_middle(&sequence, budget)),
            ("cwd", truncate_cwd(&path, budget)),
        ] {
            assert!(
                display_width(&value) <= budget,
                "{clip} exceeds {budget} columns: {value:?} has width {}",
                display_width(&value)
            );
        }
    }
}

#[test]
fn unicode_all_field_policies_fit_the_inner_width() {
    let value = VS16.repeat(80);
    let path = format!("/{value}/fix/❤\u{fe0f}leaf");
    for (policy, field) in [
        ("middle", Field::middle(value.clone())),
        ("tail", Field::tail(value.clone())),
        ("plain", Field::plain(value)),
        ("cwd", Field::cwd("cwd:   from ".into(), path)),
    ] {
        for inner in [54, 30, 2, 1, 0] {
            let fitted = field.fit(inner);
            assert!(
                display_width(&fitted) <= inner,
                "{policy} exceeds {inner} columns: {fitted:?}"
            );
        }
    }
}

#[test]
fn unicode_render_box_fits_an_overwide_title_defensively() {
    let title = format!("zynk · {}", VS16.repeat(60));
    let rows = [Field::tail("id:    msg_fixture".into())];
    for cap in [MIN_HEADER_MAX_WIDTH, DEFAULT_HEADER_MAX_WIDTH] {
        assert_bounded_box(&render_box(&title, &rows, cap), cap);
    }
}

#[test]
fn unicode_full_render_corpus_stays_closed_at_each_cap() {
    let config = HeaderConfig::default();
    for token in ["abc", "界", VS16, FAMILY, KEYCAP, "e\u{301}"] {
        let repeated = token.repeat(64);
        let source = format!("source-{repeated}");
        let destination = format!("{repeated}-target");
        let path = format!("/{repeated}/fix/{token}leaf");
        for mut pair in [Parties::local(), Parties::linked()] {
            let linked = pair.labels.hosts.is_some();
            pair.from.cwd = Some(path.clone());
            pair.to.cwd = Some(path.clone());
            let stored = record(Some(&repeated));
            let header = HeaderText::new(
                &pair.from,
                &pair.to,
                &stored,
                Some(&repeated),
                &config,
                None,
                HeaderLabels {
                    hosts: linked.then_some((source.as_str(), destination.as_str())),
                    remote_address: linked.then_some("m::afe7cc"),
                    ..pair.labels
                },
            );
            for cap in [MIN_HEADER_MAX_WIDTH, 40, 76, DEFAULT_HEADER_MAX_WIDTH] {
                assert_bounded_box(&header.full(cap), cap);
            }
        }
    }
}

#[test]
fn unicode_compact_preserves_unclipped_type_hosts_and_cwd() {
    let mut pair = Parties::linked();
    let sequence = format!("{VS16}{FAMILY}{KEYCAP}").repeat(24);
    let from_cwd = format!("/owned/{sequence}");
    pair.from.cwd = Some(from_cwd.clone());
    let config = HeaderConfig {
        style: HeaderStyle::Compact,
        fields: vec![HeaderField::To, HeaderField::Cwd],
    };
    let stored = record(None);
    let source = format!("source-{sequence}");
    let destination = format!("target-{sequence}");
    let header = render_message_header_with_labels(
        &pair.from,
        &pair.to,
        &stored,
        Some(&sequence),
        &config,
        None,
        HeaderLabels {
            hosts: Some((&source, &destination)),
            ..pair.labels
        },
    );
    assert_eq!(
        header,
        format!(
            "── zynk · {sequence} │ claude reviewer (macmini::afe7cc) → claude sysadmin (301fae) │ {source} → {destination} · cwd: {from_cwd} → /owned/target · id: {MESSAGE_ID}"
        )
    );
}

const ARIES_TEXT: &str = "♈\u{fe0e}";
const LIGHTNING_TEXT: &str = "⚡\u{fe0e}";

#[test]
fn maximal_cwd_warden_preserves_the_14_column_fill() {
    let mut pair = Parties::local();
    pair.from.agent = Some("pi".into());
    pair.from.cwd = Some(format!("/{VS16}{ARIES_TEXT}xx/fix/leaf"));
    let label = "a".repeat(56);
    let header = render_message_header_with_labels(
        &pair.from,
        &pair.to,
        &record(None),
        None,
        &HeaderConfig::default(),
        None,
        HeaderLabels {
            from: Some(&label),
            ..pair.labels
        },
    );
    let row = interior(
        header
            .lines()
            .find(|line| line.starts_with("│ from:"))
            .unwrap(),
    );
    let (prefix, shown) = row.split_once(INLINE_CWD).unwrap();
    assert_eq!(display_width(prefix) + INLINE_CWD.len(), 82);
    assert_eq!(shown, format!("/{VS16}{ARIES_TEXT}…/fix/leaf"));
    assert_eq!(display_width(shown), 14);
    assert_box(&header, 100);
}

#[test]
fn maximal_cwd_architect_fills_all_54_columns() {
    let stem = "a".repeat(42);
    let path = format!("/{stem}{LIGHTNING_TEXT}{}/fix/leaf", "x".repeat(140));
    let header = target_cwd_at(&path, 54);
    let (_, shown) = target_row(&header).split_once(INLINE_CWD).unwrap();
    assert_eq!(shown, format!("/{stem}{LIGHTNING_TEXT}…/fix/leaf"));
    assert_eq!(display_width(shown), 54);
    assert_box(&header, 100);
}

// A reference search that measures every cut, with no ordering assumption.
fn exhaustive_edge(text: &str, suffix: bool, fits: impl Fn(&str) -> bool) -> &str {
    text.char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(text.len()))
        .map(|index| {
            if suffix {
                &text[index..]
            } else {
                &text[..index]
            }
        })
        .filter(|edge| fits(edge))
        .max_by_key(|edge| edge.len())
        .unwrap()
}

fn maximal_fill_corpus() -> Vec<String> {
    let mut corpus = [
        "abcdef",
        "界abc",
        VS16,
        FAMILY,
        KEYCAP,
        "e\u{301}",
        ARIES_TEXT,
        LIGHTNING_TEXT,
    ]
    .map(|token| token.repeat(9))
    .to_vec();
    corpus.extend([
        format!("{VS16}{ARIES_TEXT}xx"),
        format!("a{LIGHTNING_TEXT}b{KEYCAP}{ARIES_TEXT}c{FAMILY}{VS16}def"),
        format!("{}x", "\u{a4f8}\u{a4fc}".repeat(10)),
    ]);
    corpus
}

#[test]
fn maximal_tail_matches_exhaustive_widths() {
    for text in maximal_fill_corpus() {
        for budget in [2, 3, 4, 5, 6, 7, 8, 11, 14, 24] {
            let expected = if display_width(&text) <= budget {
                text.clone()
            } else {
                let edge = exhaustive_edge(&text, false, |edge| {
                    display_width(&format!("{edge}…")) <= budget
                });
                format!("{edge}…")
            };
            assert_eq!(
                truncate_tail(&text, budget),
                expected,
                "tail of {text:?} at {budget}"
            );
        }
    }
}

#[test]
fn maximal_middle_matches_exhaustive_left_and_right_widths() {
    for text in maximal_fill_corpus() {
        for budget in [2, 3, 4, 5, 6, 7, 8, 11, 14, 24] {
            let expected = if display_width(&text) <= budget {
                text.clone()
            } else {
                let right_share = (budget - 1) / 2;
                let left_share = budget - 1 - right_share;
                let right = exhaustive_edge(&text, true, |right| {
                    display_width(right) <= right_share
                        && display_width(&format!("…{right}")) <= budget
                });
                let left = exhaustive_edge(&text[..text.len() - right.len()], false, |left| {
                    display_width(left) <= left_share
                        && display_width(&format!("{left}…{right}")) <= budget
                });
                format!("{left}…{right}")
            };
            assert_eq!(
                truncate_middle(&text, budget),
                expected,
                "middle of {text:?} at {budget}"
            );
        }
    }
}

#[test]
fn maximal_cwd_left_matches_exhaustive_widths() {
    for text in maximal_fill_corpus() {
        let stem = format!("/{text}{}", "x".repeat(12));
        let path = format!("{stem}/fix/leaf");
        for budget in [10, 11, 13, 14, 15, 17, 28, 54] {
            let expected = if display_width(&path) <= budget {
                path.clone()
            } else {
                let edge = exhaustive_edge(&stem, false, |edge| {
                    display_width(&format!("{edge}…/fix/leaf")) <= budget
                });
                format!("{edge}…/fix/leaf")
            };
            assert_eq!(
                truncate_cwd(&path, budget),
                expected,
                "cwd of {path:?} at {budget}"
            );
        }
    }
}

#[test]
fn maximal_full_render_large_inputs_has_bounded_cost() {
    use std::time::{Duration, Instant};

    let bytes_of = |pattern: &str, size: usize| {
        let mut value = pattern.repeat(size / pattern.len());
        value.push_str(&"x".repeat(size - value.len()));
        value
    };
    let config = HeaderConfig::default();
    let suffix = "/fix/leaf";
    let start = Instant::now();
    for pattern in [
        "a".to_owned(),
        format!("{}a", "\u{301}\u{200d}".repeat(100)),
        format!("{VS16}{ARIES_TEXT}{KEYCAP}{LIGHTNING_TEXT}{FAMILY}"),
    ] {
        let mut pair = Parties::local();
        pair.from.cwd = Some(format!(
            "/{}{suffix}",
            bytes_of(&pattern, 4096 - 1 - suffix.len())
        ));
        let kind = bytes_of(&pattern, 64 * 1024);
        assert_eq!(pair.from.cwd.as_ref().unwrap().len(), 4096);
        assert_eq!(kind.len(), 64 * 1024);
        assert_bounded_box(
            &pair.render(&config, Some(&kind), None),
            DEFAULT_HEADER_MAX_WIDTH,
        );
    }
    let elapsed = start.elapsed();
    eprintln!("three 4096-byte cwd and 64-KiB type renders in {elapsed:?}");
    assert!(
        elapsed < Duration::from_secs(5),
        "large Unicode headers took {elapsed:?}"
    );
}

fn cap_test_config(style: HeaderStyle) -> HeaderConfig {
    let mut config = HeaderConfig {
        style,
        ..HeaderConfig::default()
    };
    config.fields.push(HeaderField::Reply);
    config
}

fn cap_test_render(
    pair: &Parties,
    stored: &PersistedSend,
    kind: &str,
    labels: HeaderLabels<'_>,
    style: HeaderStyle,
) -> String {
    let config = cap_test_config(style);
    let header = HeaderText::new(
        &pair.from,
        &pair.to,
        stored,
        Some(kind),
        &config,
        None,
        labels,
    );
    match style {
        HeaderStyle::Compact => header.compact(),
        HeaderStyle::Full => header.full(4096),
    }
}

fn cap_test_party(header: &str, style: HeaderStyle, sender: bool) -> &str {
    match style {
        HeaderStyle::Compact => {
            let pair = header
                .split_once(" │ ")
                .unwrap()
                .1
                .split_once(" · ")
                .unwrap()
                .0;
            let (from, to) = pair.split_once(" → ").unwrap();
            if sender {
                from
            } else {
                to
            }
        }
        HeaderStyle::Full => {
            let prefix = if sender { "from:  " } else { "to:    " };
            header
                .lines()
                .filter(|line| line.starts_with('│'))
                .map(interior)
                .find_map(|line| line.strip_prefix(prefix))
                .unwrap()
        }
    }
}

#[test]
fn header_byte_cap_bounds_type_trace_conversation_and_id() {
    let pair = Parties::local();
    for size in [1024, 1025] {
        let kind = "k".repeat(size);
        let stored = PersistedSend {
            message_id: "i".repeat(size),
            conversation_id: "c".repeat(size - 2),
            ..record(Some(&"t".repeat(size)))
        };
        for style in [HeaderStyle::Compact, HeaderStyle::Full] {
            let header = cap_test_render(&pair, &stored, &kind, pair.labels, style);
            let head = |ch: &str| {
                if size == 1024 {
                    ch.repeat(size)
                } else {
                    format!("{}…", ch.repeat(1021))
                }
            };
            let conv = if size == 1024 {
                format!("{}#7", "c".repeat(1022))
            } else {
                format!("{}…#7", "c".repeat(1019))
            };
            for value in [head("k"), head("i"), head("t"), conv] {
                assert!(
                    header.contains(&value),
                    "missing capped value in {style:?} at {size}"
                );
            }
        }
    }
}

#[test]
fn header_byte_cap_bounds_agent_label_and_composed_party() {
    for size in [1024, 1025] {
        let long_agent = "a".repeat(size);
        let long_label = "l".repeat(size);
        let mut non_rex = Parties::local();
        non_rex.from = Party {
            agent: Some(long_agent),
            pane: Some("tty".into()),
            ..Default::default()
        };
        // The target's composed value, including the kind and separator, is size bytes.
        non_rex.to = Party {
            agent: Some("pi".into()),
            pane: Some("p".repeat(size - 3)),
            ..Default::default()
        };
        let mut rex = Parties::local();
        rex.from.cwd = None;
        rex.to.cwd = None;
        for style in [HeaderStyle::Compact, HeaderStyle::Full] {
            let stored = record(None);
            let generic =
                cap_test_render(&non_rex, &stored, "request", HeaderLabels::default(), style);
            let from = cap_test_party(&generic, style, true);
            let to = cap_test_party(&generic, style, false);
            assert_eq!(
                from,
                format!("{}…", "a".repeat(1021)),
                "agent in {style:?} at {size}"
            );
            let expected = if size == 1024 {
                format!("pi {}", "p".repeat(1021))
            } else {
                format!("pi {}…", "p".repeat(1018))
            };
            assert_eq!(to, expected, "party in {style:?} at {size}");
            let labelled = cap_test_render(
                &rex,
                &stored,
                "request",
                HeaderLabels {
                    from: Some(&long_label),
                    to: Some(&long_label),
                    ..rex.labels
                },
                style,
            );
            for sender in [true, false] {
                let shown = cap_test_party(&labelled, style, sender);
                assert_eq!(
                    shown,
                    format!("claude {}… (301fae)", "l".repeat(1005)),
                    "label in {style:?} at {size}"
                );
            }
        }
    }
}

#[test]
fn header_byte_cap_keeps_the_ends_of_cwd_and_hosts() {
    for size in [1024, 1025] {
        let mut pair = Parties::linked();
        let source = format!("left{}right", "h".repeat(size - 9));
        let destination = format!("start{}end", "d".repeat(size - 8));
        let path = format!("/root/{}/fix/leaf", "p".repeat(size - 15));
        assert_eq!(
            (source.len(), destination.len(), path.len()),
            (size, size, size)
        );
        pair.from.cwd = Some(path.clone());
        pair.to.cwd = Some(path.clone());
        let labels = HeaderLabels {
            hosts: Some((&source, &destination)),
            ..pair.labels
        };
        for style in [HeaderStyle::Compact, HeaderStyle::Full] {
            let header = cap_test_render(&pair, &record(None), "request", labels, style);
            for raw in [&source, &destination, &path] {
                let expected = if size == 1024 {
                    raw.to_string()
                } else {
                    format!("{}…{}", &raw[..511], &raw[raw.len() - 510..])
                };
                assert!(
                    header.contains(&expected),
                    "middle cap in {style:?} at {size}"
                );
            }
        }
    }
}

#[test]
fn header_byte_cap_preserves_utf8_and_generated_escape_atoms() {
    let mut pair = Parties::linked();
    let host = format!(
        "{}\u{202e}{}\u{202e}{}",
        "a".repeat(508),
        "z".repeat(128),
        "b".repeat(508)
    );
    let expected_host = format!("{}…{}", "a".repeat(508), "b".repeat(508));
    let cutoff = format!("{}\u{202e}z", "k".repeat(1018));
    let exactly = format!("{}\u{202e}", "e".repeat(1016));
    let utf8 = format!("{}界xy", "u".repeat(1020));
    pair.from.cwd = Some(format!("/{host}"));
    let record = record(None);
    for style in [HeaderStyle::Compact, HeaderStyle::Full] {
        for (kind, expected) in [
            (&cutoff, format!("{}…", "k".repeat(1018))),
            (&exactly, format!("{}\\u{{202e}}", "e".repeat(1016))),
            (&utf8, format!("{}…", "u".repeat(1020))),
        ] {
            let header = cap_test_render(
                &pair,
                &record,
                kind,
                HeaderLabels {
                    hosts: Some((&host, "void")),
                    ..pair.labels
                },
                style,
            );
            assert!(header.contains(&expected), "{style:?}");
            assert!(header.contains(&expected_host), "{style:?}");
        }
    }
}

#[test]
fn header_byte_cap_keeps_the_longest_canonical_remote_token_whole() {
    let host = "x".repeat(128);
    let address = crate::core::presentation::canonical(&host, BLOCK_REMOTE);
    assert!(crate::core::endpoint::valid_peer_host_id(&host));
    assert!(!crate::core::endpoint::valid_peer_host_id(&format!(
        "{host}x"
    )));
    assert_eq!(address.len(), 175);
    let mut pair = Parties::linked();
    pair.from = rex_party(&host, BLOCK_REMOTE, None);
    let label = "l".repeat(2048);
    for style in [HeaderStyle::Compact, HeaderStyle::Full] {
        let header = render_message_header_with_labels(
            &pair.from,
            &pair.to,
            &record(None),
            Some("request"),
            &cap_test_config(style),
            None,
            HeaderLabels {
                remote_address: None,
                from: Some(&label),
                ..pair.labels
            },
        );
        assert_eq!(header.matches(&address).count(), 2, "{style:?}");
        if style == HeaderStyle::Full {
            assert!(header
                .lines()
                .map(display_width)
                .all(|width| width == address.len() + 11));
        }
    }
}

#[test]
fn header_byte_cap_width_resets_preserve_maximal_cuts() {
    for text in [
        format!("éὄд界لا{ARIES_TEXT}{VS16}{KEYCAP}").repeat(9),
        format!("{FAMILY}é\u{301}{LIGHTNING_TEXT}ΐ\u{fe0e}لآa1").repeat(9),
    ] {
        for columns in [1, 2, 3, 6, 9, 24, 51] {
            for from_end in [false, true] {
                let fits = |edge: &str| display_width(edge) <= columns;
                assert_eq!(
                    fitting_edge(&text, from_end, columns, fits),
                    exhaustive_edge(&text, from_end, fits),
                    "{text:?} at {columns} columns from end={from_end}"
                );
            }
        }
    }
}

struct HeaderLatencyCase {
    pair: Parties,
    kind: String,
    label: String,
    source: String,
    destination: String,
    stored: PersistedSend,
}

impl HeaderLatencyCase {
    fn new(size: usize, pattern: &str) -> Self {
        let bytes = |size: usize| {
            let mut value = pattern.repeat(size / pattern.len());
            value.push_str(&"!".repeat(size - value.len()));
            value
        };
        let mut pair = Parties::linked();
        pair.from.cwd = Some(format!("/{}/fix/leaf", bytes(size - 10)));
        pair.to.cwd = pair.from.cwd.clone();
        let kind = bytes(size);
        let label = bytes(size);
        let source = bytes(size);
        let destination = format!(">{}", bytes(size - 1));
        assert_eq!(pair.from.cwd.as_ref().unwrap().len(), size);
        assert_eq!(kind.len(), size);
        Self {
            pair,
            kind,
            label,
            source,
            destination,
            stored: record(Some(TRACE)),
        }
    }

    fn render(&self, config: &HeaderConfig) -> String {
        render_message_header_with_labels(
            &self.pair.from,
            &self.pair.to,
            &self.stored,
            Some(&self.kind),
            config,
            None,
            HeaderLabels {
                from: Some(&self.label),
                to: Some(&self.label),
                hosts: Some((&self.source, &self.destination)),
                ..self.pair.labels
            },
        )
    }

    fn samples(&self, config: &HeaderConfig) -> [std::time::Duration; 9] {
        use std::{hint::black_box, time::Instant};

        black_box(self.render(config));
        let mut samples = std::array::from_fn(|_| {
            let start = Instant::now();
            let header = black_box(black_box(self).render(black_box(config)));
            let elapsed = start.elapsed();
            black_box(header);
            elapsed
        });
        samples.sort_unstable();
        samples
    }
}

#[cfg(not(debug_assertions))]
fn header_latency_patterns() -> [(&'static str, String); 9] {
    [
        ("ascii", "abc123".into()),
        ("punctuation", "!?~_".into()),
        ("cjk", "界漢".into()),
        ("latin", "éœ".into()),
        ("greek", "αβ".into()),
        ("arabic", "لا".into()),
        ("modifiers", "👩🏽".into()),
        ("zero-width", format!("a{}", "\u{200b}\u{301}".repeat(32))),
        (
            "selectors",
            format!("{VS16}{ARIES_TEXT}{KEYCAP}{LIGHTNING_TEXT}{FAMILY}"),
        ),
    ]
}

#[test]
fn header_byte_cap_limits_debug_latency_growth() {
    let small = HeaderLatencyCase::new(1024, "!");
    let large = HeaderLatencyCase::new(65536, "!");
    let legacy_boundary = HeaderLatencyCase::new(12288, "!");
    for style in [HeaderStyle::Full, HeaderStyle::Compact] {
        let config = cap_test_config(style);
        let baseline = small.samples(&config)[4];
        for (size, case) in [(12288, &legacy_boundary), (65536, &large)] {
            let elapsed = case.samples(&config)[4];
            eprintln!("{style:?} {size} bytes: {elapsed:?}, 1024-byte baseline {baseline:?}");
            assert!(
                elapsed <= baseline * 4,
                "{style:?} {size} bytes: {elapsed:?} exceeds 4 × {baseline:?}"
            );
        }
    }
}

#[cfg(not(debug_assertions))]
#[test]
#[ignore = "release latency evidence"]
fn header_byte_cap_release_latency_table() {
    use std::time::Duration;

    let limit = Duration::from_millis(2);
    let mut highest = Duration::ZERO;
    for (pattern, content) in header_latency_patterns() {
        for size in [1023, 1024, 1025, 12287, 12288, 12289, 65536, 147456] {
            let case = HeaderLatencyCase::new(size, &content);
            for style in [HeaderStyle::Full, HeaderStyle::Compact] {
                let times = case.samples(&cap_test_config(style));
                highest = highest.max(times[8]);
                println!(
                    "CAP-LATENCY,{pattern},{size},{style:?},{},{}",
                    times[4].as_nanos(),
                    times[8].as_nanos()
                );
            }
        }
    }
    assert!(
        highest <= limit,
        "maximum release render {highest:?} exceeds {limit:?}"
    );
}
