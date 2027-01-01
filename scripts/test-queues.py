"""Run the production queue actor and MCP routing tests in a disposable Android guest."""
import os
import re
import secrets
import tempfile
from pathlib import Path

from emulator_sdk import CACHE, emulator, prepare, require


def main():
    os.umask(0o077)
    binary = CACHE / "chat-guest"
    require(binary.is_file(), "Run test-emulator.sh --queues to build the guest binary")
    with (
        tempfile.TemporaryDirectory(dir=CACHE, prefix="queues-") as tmp,
        emulator(prepare(), Path(tmp), "queues" + secrets.token_hex(7)) as guest,
    ):
        guest.verify()
        path = "/data/local/tmp/queue-tests"
        guest.adb("push", str(binary), path)
        guest.shell(f"chmod 700 {path}")
        guest.verify()
        # Tempdir fixtures contain only synthetic events and ephemeral test identities.
        result = guest.adb("shell", "-n",
            f"TMPDIR=/data/local/tmp {path} shared::subscriptions:: app_policies::tests:: "
            "app_policy_publish_invalidates_ mcp_readonly::review::shared_ "
            "unidentified_taps_ tap_preview_ ui_action::tests::coordinate_ batch_preflights_unidentified_ "
            "mcp_readonly::review::subscription_mcp_ --test-threads=3; echo EXIT=$?", timeout=90).decode()
        if not result.strip().endswith("EXIT=0"):
            failed = re.findall(r"^test ([a-z0-9_:]+) \.\.\. FAILED", result, re.MULTILINE)
            raise RuntimeError("Android queue test failures " + ", ".join(failed))
        require("app_policy_publish_invalidates_live_grant_dispatch_and_pending_approval ... ok" in result and
                "unidentified_taps_need_separate_display_and_session_grants ... ok" in result and
                "tap_preview_requires_live_owner_request_and_unchanged_frame ... ok" in result and
                "unidentified_taps_require_opt_in_and_cannot_expand_submit_or_drag ... ok" in result and
                "coordinate_rejects_changed_or_obscured_windows ... ok" in result and
                "batch_preflights_unidentified_coordinates_separately_from_selectors ... ok" in result and
                "coordinate_requires_an_unambiguous_live_label_and_keeps_outbound_risk ... ok" in result and
                "concurrent_publishes_have_one_winner ... ok" in result and
                "concurrent_actors_reserve_only_one_interval ... ok" in result and
                "subscription_mcp_routing_keeps_ack_separate_from_message_access ... ok" in result,
                "Missing queue, app policy or MCP tests")
        summary = re.search(r"test result: ok. (\d+) passed; 0 failed", result)
        require(summary, "Guest queue tests failed")
        print(f"Android 16 queue, app policy and MCP tests passed ({summary[1]})")


if __name__ == "__main__":
    main()
