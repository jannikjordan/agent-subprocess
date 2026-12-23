Fix slow Codex account checks and inventory on hosts with many saved sessions. The check no longer makes Codex index them again. It now opens Codex's own databases, as a normal `codex` start does.
