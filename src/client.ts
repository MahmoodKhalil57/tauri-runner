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

const cli = (host: Host, provider: Provider): Connector => ({
  status: async () => status((await host("connection_status", { provider })) as Reply),
  connect: async (show) => {
    const step = (await host("login_begin", { provider })) as { code: string; url: string };
    show({ kind: "code", code: step.code, url: step.url, open: () => void host("open_url", { url: step.url }) });
    return status((await host("login_finish", { provider })) as Reply);
  },
});

export const hostConnectors = (host: Host): Record<Provider, Connector> => ({
  github: cli(host, "github"),
  cloudflare: cli(host, "cloudflare"),
});

export const client = () => {
  const host = desktopHost();
  return host ? { host, connectors: hostConnectors(host) } : {};
};
