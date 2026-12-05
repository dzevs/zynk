"""Keep the two-target source tree free of undeclared platform branches."""

import pathlib
import re
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[1]
SOURCE_ROOTS = (ROOT / "src", ROOT / "tests")

# These seven test-only gates predate the B2 end-state port.
ALLOWED_UNIX_CFG_ITEMS = {
    ("src/api/server/pane_graphics_stream.rs", "pane_graphics_stream_dispatches_binary_frames"),
    ("src/api/server/pane_graphics_stream.rs", "pane_graphics_stream_reports_open_errors_before_ack"),
    ("src/api/server/pane_graphics_stream.rs", "pane_graphics_stream_closes_claim_after_open_timeout"),
    (
        "src/api/server/pane_graphics_stream.rs",
        "pane_graphics_stream_closes_claim_when_client_disconnects_before_ack",
    ),
    ("src/app/api/plugins/mod.rs", "m844_startup_manifest_runs_once_isolates_failures_and_redacts_argv"),
    ("src/app/api/plugins/runtime.rs", "<no-function>"),
    (
        "src/server/headless.rs",
        "headless_scheduled_tasks_start_pending_agent_resume_without_foreground_client",
    ),
}

ALLOWED_PLATFORM_CFG_ITEMS = {
    ("src/main.rs", "cfg",
     'not(any(all(target_os="linux",target_arch="x86_64",target_pointer_width="64",'
     'any(target_env="gnu",target_env="musl")),'
     'all(target_os="macos",target_arch="aarch64"),))'),
}

ALLOWED_PLATFORM_TEST_ITEMS = {
    "src/app/api/agents.rs": {"a2_assert_canonical_agent_admission"},
    "tests/support/pane_authority.rs": {"request_from_pane", "prepare_for_agent"},
    "tests/zynk_native_cli.rs": {"run_cli"},
    "src/api/server.rs": {
        "m832b_stream_socket_preserves_caller_and_invalidates_before_close_response",
        "m832a_static_socket_dispatch_preserves_caller_completion_and_response",
        "m829_socket_response_completion_preserves_caller_and_response",
    },
    "src/remote/attach.rs": {
        "execute_remote_fixture", "assert_only_status_used_held_image",
        "new_for_custody_race", "run_bridge",
    },
    "src/workspace/git/status.rs": {
        "cache_key_from_space_preserves_non_utf8_checkout_path",
        "dirty_status_counts_rename_sides_and_non_utf8_names",
    },
    "tests/auto_detect.rs": {"socket_peer_pid"},
    "tests/cli_wrapper.rs": {
        "run_shell_hook_with_env",
        "run_caller_cli",
        "a_remote_bridge_bootstraps_its_running_image_after_path_replacement",
        "pane_input_current_authenticates_then_updates_the_canonical_pane",
    },
    "tests/client_image_drop.rs": {"await_terminal_setup"},
    "tests/linux_image_artifact.rs": {"<file>"},
    "tests/live_handoff.rs": {
        "server_ptmx_fd_count", "report_pi_agent", "handoff_receipt_after_snapshot",
        "darwin_wrapper_handoff_refuses_before_authority_transfer",
        "a2_live_handoff_does_not_activate_a_hook_whose_owner_exited_after_capture",
    },
    "tests/support/mod.rs": {
        "iter_worktree_server_pids", "proc_link_target", "read_cmdline",
        "read_process_environment", "darwin_process",
    },
    "tests/zynk_receipt.rs": {
        "darwin_handoff_refuses_an_inflight_report_without_waiting_on_app",
        "darwin_assets_find_path_helper_after_image_path_is_removed",
        "darwin_mach_handoff_ignores_a_queued_dead_reply_port",
        "darwin_mach_symlink_server_image_keeps_authority_ready",
        "darwin_mach_symlink_import_handoff_preserves_unix_refusal",
        "shipped_shell_hooks_preserve_native_identity_and_receipt_admission",
        "a2_letta_shipped_session_start_survives_save_and_known_binary_restore",
        "current_reply_budget_is_mach_only_without_truncation_or_fallback",
        "darwin_shipped_assets_use_real_pane_helpers_without_unix_fallback",
        "darwin_authority_helper_refuses_generic_relay_and_bounds_stalled_stdin",
        "darwin_authority_helper_bounds_stdin_with_inherited_ignored_alarm",
        "darwin_authority_helper_bounds_stdin_with_inherited_blocked_alarm",
        "assert_darwin_helper_alarm",
        "run_cli",
        "invoke_shipped_hermes_hook",
        "opencode_child_prompt_through_the_real_asset",
        "darwin_mach_authority_is_ready_after_immediate_orderly_restart",
        "darwin_pane_input_current_updates_only_its_canonical_pane",
        "darwin_mach_authority_registers_existing_owner_and_keeps_unix_refused",
        "darwin_mach_authority_helper_preserves_large_current_response",
        "stop_darwin_fixture_server", "darwin_authority_directory",
        "darwin_namespace_is_released",
        "darwin_mach_authority_setup_failure_keeps_server_and_panes_usable",
        "darwin_mach_authority_recovers_only_a_dead_owned_generation_after_crash",
        "darwin_mach_authority_handoff_keeps_one_receiver_and_rolls_back_before_commit",
        "darwin_mach_live_owner_survives_image_replacement_but_reregistration_keeps_original_pin",
        "darwin_pane_authority_refuses_without_changing_delivery",
        "an_identity_report_from_outside_the_pane_is_refused",
    },
}


def _rust_files():
    for root in SOURCE_ROOTS:
        yield from sorted(root.rglob("*.rs"))


def _relative(path):
    return path.relative_to(ROOT).as_posix()


def _next_function(lines, start):
    for line in lines[start + 1 :]:
        match = re.search(r"\bfn\s+([A-Za-z0-9_]+)\s*\(", line)
        if match:
            return match.group(1)
        if line.strip() and not line.lstrip().startswith("#"):
            break
    return "<no-function>"


def _skip_non_code(source, start):
    if source.startswith("//", start):
        newline = source.find("\n", start + 2)
        return len(source) if newline < 0 else newline
    if source.startswith("/*", start):
        depth = 1
        cursor = start + 2
        while cursor < len(source) and depth:
            if source.startswith("/*", cursor):
                depth += 1
                cursor += 2
            elif source.startswith("*/", cursor):
                depth -= 1
                cursor += 2
            else:
                cursor += 1
        return cursor

    char_prefix = re.match(r"b?'", source[start:])
    if char_prefix:
        cursor = start + char_prefix.end()
        if cursor >= len(source):
            return None
        if source[cursor] == "\\":
            cursor += 1
            if cursor >= len(source):
                return None
            if source[cursor] == "x":
                cursor += 3
            elif source[cursor] == "u" and cursor + 1 < len(source) and source[cursor + 1] == "{":
                end = source.find("}", cursor + 2)
                if end < 0:
                    return None
                cursor = end + 1
            else:
                cursor += 1
        else:
            cursor += 1
        if cursor < len(source) and source[cursor] == "'":
            return cursor + 1
        return None

    raw = re.match(r"(?:b|c)?r(#{0,255})\"", source[start:])
    if raw:
        terminator = '"' + raw.group(1)
        end = source.find(terminator, start + raw.end())
        return len(source) if end < 0 else end + len(terminator)

    prefix = re.match(r"(?:b|c)?\"", source[start:])
    if prefix:
        cursor = start + prefix.end()
        escaped = False
        while cursor < len(source):
            char = source[cursor]
            cursor += 1
            if escaped:
                escaped = False
            elif char == "\\":
                escaped = True
            elif char == '"':
                break
        return cursor
    return None


def _matching_paren(source, opening):
    depth = 0
    cursor = opening
    while cursor < len(source):
        skipped = _skip_non_code(source, cursor)
        if skipped is not None:
            cursor = skipped
            continue
        char = source[cursor]
        if char == "(":
            depth += 1
        elif char == ")":
            depth -= 1
            if depth == 0:
                return cursor
        cursor += 1
    raise AssertionError(f"unterminated cfg expression at byte {opening}")


_SCAN_TOKEN = re.compile(
    r'//|/\*|b?\'|(?:b|c)?r#{0,255}"|(?:b|c)?"|#!?\s*\[\s*(?:cfg_attr|cfg)\s*\(|\bcfg\s*!\s*\('
)


def _cfg_constructs(source):
    constructs = []
    cursor = 0
    line = 1
    while cursor < len(source):
        token = _SCAN_TOKEN.search(source, cursor)
        if token is None:
            break
        line += source.count("\n", cursor, token.start())
        cursor = token.start()

        attribute = re.match(r"(#!?)\s*\[\s*(cfg_attr|cfg)\s*\(", source[cursor:])
        macro = re.match(r"cfg\s*!\s*\(", source[cursor:])
        if attribute:
            opening = cursor + attribute.end() - 1
            end = _matching_paren(source, opening)
            constructs.append(
                {
                    "line": line,
                    "inner": attribute.group(1) == "#!",
                    "form": attribute.group(2),
                    "expression": source[opening + 1 : end],
                }
            )
            line += source.count("\n", cursor, end + 1)
            cursor = end + 1
            continue
        if macro and (cursor == 0 or not (source[cursor - 1].isalnum() or source[cursor - 1] == "_")):
            opening = cursor + macro.end() - 1
            end = _matching_paren(source, opening)
            constructs.append(
                {
                    "line": line,
                    "inner": False,
                    "form": "cfg!",
                    "expression": source[opening + 1 : end],
                }
            )
            line += source.count("\n", cursor, end + 1)
            cursor = end + 1
            continue
        skipped = _skip_non_code(source, cursor)
        if skipped is None:
            skipped = token.end()
        line += source.count("\n", cursor, skipped)
        cursor = skipped
    return constructs


def _forbidden_cfgs(path, source):
    offenders = []
    for construct in _cfg_constructs(source):
        expression = construct["expression"]
        compact = re.sub(r"\s+", "", expression)
        targets = re.findall(r'\btarget_os\s*=\s*"([^"]+)"', expression)
        forbidden = (
            re.search(r"\bwindows\b", expression)
            or re.search(r"\bnot\s*\(\s*unix\s*\)", expression)
            or bool(targets)
            or re.search(r'\btarget_env\s*=\s*"msvc"', expression)
            or re.search(r'\btarget_vendor\s*=\s*"apple"', expression)
            or re.search(
                r'\bnot\s*\(\s*target_os\s*=\s*"linux"\s*\)', expression
            )
        )
        allowed = (path, construct["form"], compact)
        if (
            forbidden
            and not path.startswith("src/platform/")
            and allowed not in ALLOWED_PLATFORM_CFG_ITEMS
            and not _is_named_platform_test(path, source, construct)
        ):
            offenders.append(
                f'{path}:{construct["line"]}:{construct["form"]}({compact})'
            )
    return offenders


def _is_named_platform_test(path, source, construct):
    items = ALLOWED_PLATFORM_TEST_ITEMS.get(path, ())
    if not items:
        return False
    lines = source.splitlines()
    before = lines[:construct["line"] - 1]
    if path.startswith("src/") and not re.search(
        r"(?m)^#\[cfg\(test\)\]\nmod tests\s*\{", "\n".join(before)
    ):
        return False
    if construct["inner"]:
        return "<file>" in items
    item_pattern = r"\b(?:fn|mod)\s+([A-Za-z0-9_]+)\s*[({]"
    if construct["form"] == "cfg":
        for line in lines[construct["line"]:]:
            if not line.strip() or line.lstrip().startswith("#"):
                continue
            match = re.search(item_pattern, line)
            if match:
                return match.group(1) in items
            break
    for line in reversed(before):
        match = re.search(r"\bfn\s+([A-Za-z0-9_]+)\s*\(", line)
        if match:
            return match.group(1) in items
    return False


class PlatformSourceTests(unittest.TestCase):
    def test_target_cfg_selectors_are_confined_to_declared_paths(self):
        offenders = []
        for path in _rust_files():
            offenders.extend(_forbidden_cfgs(_relative(path), path.read_text()))
        self.assertEqual(offenders, [], f"undeclared target cfg selectors: {offenders}")

    def test_unix_cfg_gates_stay_at_the_pre_b2_test_only_floor(self):
        actual = set()
        for path in _rust_files():
            source = path.read_text()
            lines = source.splitlines()
            for construct in _cfg_constructs(source):
                if re.search(r"\bunix\b", construct["expression"]):
                    item = "<file>" if construct["inner"] else _next_function(lines, construct["line"] - 1)
                    actual.add((_relative(path), item))
        self.assertEqual(
            actual,
            ALLOWED_UNIX_CFG_ITEMS,
            "source gained or lost an undeclared cfg(unix) gate",
        )

    def test_cfg_scanner_catches_inner_macro_cfg_attr_and_non_linux_target(self):
        snippets = {
            "inner": "#![cfg(windows)]\nfn main() {}\n",
            "macro": "fn main() { let _ = cfg!(windows); }\n",
            "cfg_attr": "#[cfg_attr(windows, allow(dead_code))]\nfn main() {}\n",
            "target": 'fn main() { let _ = cfg!(target_os = "macos"); }\n',
            "char_quote": "const QUOTE: char = '\"';\n#[cfg(windows)]\nfn main() {}\n",
            "escaped_char_quote": "const QUOTE: char = '\\\"';\n#[cfg(windows)]\nfn main() {}\n",
            "byte_char_quote": "const QUOTE: u8 = b'\"';\n#[cfg(windows)]\nfn main() {}\n",
            "lifetime": "fn borrow<'a>(value: &'a str) -> &'a str { value }\n#[cfg(windows)]\nfn main() {}\n",
            "not_linux": '#[cfg(not(target_os = "linux"))]\nfn main() {}\n',
            "msvc": '#[cfg(target_env = "msvc")]\nfn main() {}\n',
            "apple": '#[cfg(target_vendor = "apple")]\nfn main() {}\n',
        }
        for name, source in snippets.items():
            with self.subTest(name=name):
                self.assertTrue(_forbidden_cfgs(f"{name}.rs", source))

    def test_cfg_scanner_ignores_comments_and_string_literals(self):
        source = '''
// #![cfg(windows)]
const TEXT: &str = "cfg!(target_os = \\"macos\\")";
/* #[cfg_attr(windows, allow(dead_code))] */
'''
        self.assertEqual(_forbidden_cfgs("ignored.rs", source), [])

    def test_named_test_exception_does_not_allow_production_selector(self):
        source = 'fn execute_remote_fixture() { let _ = cfg!(target_os = "macos"); }'
        self.assertTrue(_forbidden_cfgs("src/remote/attach.rs", source))
        test_source = '#[cfg(test)]\nmod tests {\nfn unreviewed() {\nlet _ = cfg!(target_os = "macos");\n}\n}'
        self.assertTrue(_forbidden_cfgs("src/remote/attach.rs", test_source))

    def test_cfg_attribute_parser_matches_every_line_start_attribute(self):
        pattern = re.compile(
            r"(?m)^[ \t]*#!?[ \t]*\[[ \t]*cfg(?:_attr)?[ \t]*\("
        )
        mismatches = []
        for path in _rust_files():
            source = path.read_text()
            plain = len(pattern.findall(source))
            parsed = sum(
                construct["form"] in {"cfg", "cfg_attr"}
                for construct in _cfg_constructs(source)
            )
            if plain != parsed:
                mismatches.append(f"{_relative(path)}: plain={plain}, parsed={parsed}")
        self.assertEqual(mismatches, [], f"cfg scanner lost attribute parity: {mismatches}")


if __name__ == "__main__":
    unittest.main()
