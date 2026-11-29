// The packaged extension in a real VS Code: installs `colibri.vsix` (build it first with
// `npm run package`) into a fresh extensions folder, starts VS Code (downloaded by
// @vscode/test-electron) and runs `host/suite.js` inside it. That opens a `.colibri` file and
// waits for the language server's diagnostics, formats a document, and checks that the debugger
// is contributed. `colibri` must be on PATH, or named by COLIBRI. On Linux run it under xvfb-run.
//
//   node test/run.mjs
import { spawnSync } from "node:child_process";
import { mkdtempSync, mkdirSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { delimiter, dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import {
  downloadAndUnzipVSCode,
  resolveCliArgsFromVSCodeExecutablePath,
  runTests,
} from "@vscode/test-electron";

const here = dirname(fileURLToPath(import.meta.url));
const vsix = resolve(here, "..", "colibri.vsix");

if (process.env.COLIBRI) {
  process.env.PATH = dirname(resolve(process.env.COLIBRI)) + delimiter + process.env.PATH;
}

const scratch = mkdtempSync(join(tmpdir(), "colibri-vscode-"));
const extensionsDir = join(scratch, "extensions");
const userDataDir = join(scratch, "user");
const workspace = join(scratch, "workspace");
mkdirSync(workspace);
// A type error the server must report, and a file to format.
writeFileSync(join(workspace, "bad.colibri"), 'fn main() {\n    let x: Int = "hello"\n    print(x)\n}\n');
writeFileSync(join(workspace, "ugly.colibri"), "fn main() {\nprint(  1+2 )\n}\n");

const vscodeExecutablePath = await downloadAndUnzipVSCode(process.env.VSCODE_VERSION ?? "stable");
const [cli, ...cliArgs] = resolveCliArgsFromVSCodeExecutablePath(vscodeExecutablePath);
const install = spawnSync(
  cli,
  [...cliArgs, "--extensions-dir", extensionsDir, "--user-data-dir", userDataDir, "--install-extension", vsix],
  { encoding: "utf8", stdio: "inherit", shell: process.platform === "win32" },
);
if (install.status !== 0) {
  console.error(`installing ${vsix} failed`);
  process.exit(1);
}

try {
  await runTests({
    vscodeExecutablePath,
    // A tiny extension that only carries the test suite: the extension under test is the one
    // installed from the .vsix above, not this folder.
    extensionDevelopmentPath: join(here, "host"),
    extensionTestsPath: join(here, "host", "suite.js"),
    launchArgs: [
      workspace,
      "--extensions-dir",
      extensionsDir,
      "--user-data-dir",
      userDataDir,
      "--disable-workspace-trust",
      "--skip-welcome",
      "--skip-release-notes",
    ],
  });
} catch (e) {
  console.error(`the tests in VS Code failed: ${e}`);
  process.exit(1);
}
