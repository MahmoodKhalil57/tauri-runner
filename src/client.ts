import { invoke } from "@tauri-apps/api/core";
import type { ConnectionStatus, Connector } from "saastemlycrm-design-system/contracts";

type Provider = "github" | "cloudflare";

interface Reply {
  connected: boolean;
  account?: string | null;
}

const status = (reply: Reply): ConnectionStatus => ({
  connected: reply.connected,
  ...(reply.account ? { account: reply.account } : {}),
});

export const inDesktopApp = (): boolean => typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

export type Host = (command: string, args?: Record<string, unknown>) => Promise<unknown>;

export const desktopHost = (): Host | undefined =>
  inDesktopApp() ? (command, args) => invoke(command, args) : undefined;

const cli = (provider: Provider): Connector => ({
  status: async () => status(await invoke<Reply>("connection_status", { provider })),
  connect: async (show) => {
    const step = await invoke<{ code: string; url: string }>("login_begin", { provider });
    show({ kind: "code", code: step.code, url: step.url, open: () => void invoke("open_url", { url: step.url }) });
    return status(await invoke<Reply>("login_finish", { provider }));
  },
});

export function desktopConnectors(): Record<Provider, Connector> | undefined {
  return inDesktopApp() ? { github: cli("github"), cloudflare: cli("cloudflare") } : undefined;
}
