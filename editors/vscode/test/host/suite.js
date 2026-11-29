// Runs inside VS Code (see `../run.mjs`), against the Colibri extension installed from the .vsix.
const assert = require("node:assert");
const path = require("node:path");
const vscode = require("vscode");

async function waitFor(what, timeoutMs, probe) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const got = await probe();
    if (got) return got;
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`);
    await new Promise((r) => setTimeout(r, 200));
  }
}

async function run() {
  const ext = vscode.extensions.getExtension("colibri-lang.colibri");
  assert.ok(ext, "the Colibri extension is installed");

  const root = vscode.workspace.workspaceFolders[0].uri.fsPath;
  const bad = await vscode.workspace.openTextDocument(path.join(root, "bad.colibri"));
  assert.strictEqual(bad.languageId, "colibri", "a .colibri file gets the colibri language");
  await vscode.window.showTextDocument(bad);
  await waitFor("the extension to activate", 30000, () => ext.isActive);

  // Diagnostics come from `colibri lsp`: the bundle started the language client.
  const diags = await waitFor("diagnostics from colibri lsp", 60000, () => {
    const d = vscode.languages.getDiagnostics(bad.uri);
    return d.length > 0 ? d : undefined;
  });
  console.log(`diagnostics: ${diags.map((d) => d.message).join("; ")}`);
  assert.ok(
    diags.some((d) => d.message.includes("unknown type `Int`")),
    "the server reports the unknown type",
  );
  assert.strictEqual(diags[0].range.start.line, 1);

  // Formatting goes through the server too.
  const ugly = await vscode.workspace.openTextDocument(path.join(root, "ugly.colibri"));
  const edits = await waitFor("formatting edits", 30000, async () => {
    const e = await vscode.commands.executeCommand(
      "vscode.executeFormatDocumentProvider",
      ugly.uri,
      { tabSize: 4, insertSpaces: true },
    );
    return e && e.length > 0 ? e : undefined;
  });
  const we = new vscode.WorkspaceEdit();
  we.set(ugly.uri, edits);
  await vscode.workspace.applyEdit(we);
  assert.strictEqual(ugly.getText(), "fn main() {\n    print(1 + 2)\n}\n");

  // The debugger is contributed (`colibri debug` itself is tested in crates/colibri-dap).
  const debuggers = ext.packageJSON.contributes.debuggers.map((d) => d.type);
  assert.deepStrictEqual(debuggers, ["colibri"]);
  console.log("the Colibri extension works in VS Code");
}

module.exports = { run };
