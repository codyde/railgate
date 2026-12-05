import type { JsonRpcPeer } from "./rpc.js";

export type UiLogLevel = "info" | "warn" | "error" | "success";

export interface UiPromptParams {
  message: string;
  placeholder?: string;
  default?: string;
  secret?: boolean;
}

export interface UiSelectOption {
  value: string;
  label: string;
  hint?: string;
}

/**
 * Every interactive capability the host owns. The plugin never reads the TTY;
 * it only asks the host through JSON-RPC.
 */
export interface Ui {
  log(level: UiLogLevel, message: string): void;
  progress(message: string): void;
  progressDone(message: string, ok: boolean): void;
  openUrl(url: string): Promise<void>;
  prompt(params: UiPromptParams): Promise<string>;
  confirm(message: string, defaultValue?: boolean): Promise<boolean>;
  select(message: string, options: UiSelectOption[]): Promise<string>;
}

/** UI implementation backed by plugin -> host JSON-RPC requests. */
export function createRpcUi(peer: JsonRpcPeer): Ui {
  return {
    log(level, message) {
      peer.notify("ui/log", { level, message });
    },
    progress(message) {
      peer.notify("ui/progress", { message });
    },
    progressDone(message, ok) {
      peer.notify("ui/progress_done", { message, ok });
    },
    async openUrl(url) {
      await peer.request("ui/open_url", { url });
    },
    async prompt(params) {
      const result = await peer.request<{ value?: string }>("ui/prompt", params);
      return result?.value ?? "";
    },
    async confirm(message, defaultValue = false) {
      const result = await peer.request<{ value?: boolean }>("ui/confirm", {
        message,
        default: defaultValue,
      });
      return result?.value ?? false;
    },
    async select(message, options) {
      const result = await peer.request<{ value?: string }>("ui/select", {
        message,
        options,
      });
      return result?.value ?? "";
    },
  };
}
