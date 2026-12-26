/** The lines that install the CLI, as the docs give them. */
export const INSTALL_COMMANDS = {
  linux: "curl -fsSL https://exeora.dev/linux/install.sh | sh",
  macos: "curl -fsSL https://exeora.dev/macos/install.sh | sh",
  windows: "irm https://exeora.dev/windows/install.ps1 | iex",
} as const;

/**
 * How to bring a machine to the current release.
 *
 * `exeora upgrade` does it everywhere but on a Mac with 0.21.0: that release
 * refuses the temporary folder of macOS, which is behind a link, and the
 * command that runs is the installed one, so no later release can mend it.
 */
export function updateCommand(machine: { platform: string; cliVersion: string | null }): string {
  const cannotUpgrade = machine.platform === "darwin" && machine.cliVersion === "0.21.0";
  return cannotUpgrade ? INSTALL_COMMANDS.macos : "exeora upgrade";
}
