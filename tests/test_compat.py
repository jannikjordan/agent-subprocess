import unittest

from agent_subprocess._compat import declared_options
from agent_subprocess._providers import Launch

CODEX_HELP = (
    "Run Codex\n\nUsage: codex exec\n\nCommands:\n  --not-a-command\n\n"
    "Options:\n  -c, --config <key=value>\n          Pass `--in-description`\n\n"
    "          --also-description\n\n      --json\r\n          Print events\n"
    "  -i, --image <FILE>...\n"
)
CLAUDE_HELP = (
    "Usage: claude\n\nOptions:\n  --allowedTools, --allowed-tools <t...>\n"
    "      --wrapped-at-six is a description\n"
    "  -p, --print   Print --other and exit\n"
    "                                        --wrapped-at-forty\n\n"
    "Commands:\n  --later\n"
)


class CompatibilityTest(unittest.TestCase):
    def test_only_declaration_columns_of_the_options_block_count(self):
        self.assertEqual(
            declared_options("codex", CODEX_HELP),
            {"--config", "--image", "--json", "-c", "-i"},
        )
        self.assertEqual(
            declared_options("claude", CLAUDE_HELP),
            {"--allowed-tools", "--allowedTools", "--print", "-p"},
        )
        self.assertEqual(declared_options("claude", "Optionen:\n  --print\n"), set())

    def test_requirements_are_the_literal_launched_options(self):
        launch = Launch(("run",), ("-c", "a=1", "--tools", "", "-"), ("--safe",))
        self.assertEqual(launch.argv, ["--safe", "run", *launch.args])
        self.assertEqual(
            launch.required, [((), {"--safe"}), (("run",), {"-c", "--tools"})]
        )


if __name__ == "__main__":
    unittest.main()
