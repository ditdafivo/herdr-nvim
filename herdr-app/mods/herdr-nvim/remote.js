// Machine identities belong to spaces, never to the currently shown agent.
import { exec, spaces } from "herdr";
import { bin } from "./path.js";
export function machineOf(tab) {
  return spaces().find((s) => s.tabs.some((t) => t.id === tab))?.machine ?? null;
}
export const onArgs = (machine) => machine ? ["--on", machine] : [];
// The local coordinator prepares the runtime and services window requests.
export function remoteExec(command, args = [], machine = null) {
  return exec(bin(), [command, ...args, ...onArgs(machine)], { timeout: 600000 });
}
export async function pollWindows(cx, stopped) {
  const running = new Set();
  while (!stopped()) {
    const machines = [...new Set(spaces().map((s) => s.machine).filter(Boolean))];
    for (const machine of machines) {
      if (running.has(machine)) continue;
      running.add(machine);
      // A disconnected host must not delay another host's window requests.
      cx.spawn(async (cx) => {
        try {
          while (!stopped() && spaces().some((s) => s.machine === machine)) {
            const r = await remoteExec("app-remote-poll", [], machine).catch(() => null);
            await cx.sleep(r?.code === 0 ? 300 : 2000);
          }
        } finally { running.delete(machine); }
      });
    }
    await cx.sleep(1000);
  }
}
