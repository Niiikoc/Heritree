// Opening working-tree files with the system's default app.

import { openPath } from "@tauri-apps/plugin-opener";
import type { Ask } from "./ui";

/** File types whose default "open" action runs them. On Windows a `.js` file
 *  runs in Windows Script Host and a `.py` file in Python, which is not what
 *  someone clicking Open in a Git client expects, least of all for a file
 *  that came from someone else's repository. */
const RUNS = new Set([
  "exe", "com", "bat", "cmd", "msi", "msp", "scr", "pif", "cpl", "hta", "lnk", "url", "reg", "inf",
  "js", "jse", "vbs", "vbe", "wsf", "wsh", "ps1", "psm1", "jar", "appref-ms", "application",
  "py", "pyw", "rb", "pl", "sh", "command", "app", "desktop",
]);

/** Opens `path` with its default app, asking first when that would run it. */
export async function openFile(path: string, ask: Ask): Promise<void> {
  const name = path.split(/[\\/]/).pop() ?? path;
  const ext = name.includes(".") ? name.split(".").pop()!.toLowerCase() : "";
  if (RUNS.has(ext)) {
    const ok = await ask({
      title: `Run ${name}?`,
      message:
        `The default app for .${ext} files runs them as programs instead of showing them. ` +
        "Open it in your editor yourself, or continue only if you trust this file.",
      confirm: "Run it",
      danger: true,
    });
    if (!ok) return;
  }
  await openPath(path).catch(() => {});
}
