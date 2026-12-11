import { useCallback, useEffect, useState } from "react";
import { rpc, usePluginI18n } from "../host/runtime";

type Tools = { mode: "mcp" | "host_api" | "none"; connected: boolean; plugins: string[]; error: string | null };

export type PhoneState = {
  status: "none" | "creating" | "waiting" | "paired";
  admin: boolean;
  name: string | null;
  live: boolean;
  listening: boolean;
  language: string;
  error: string | null;
  ghostly: boolean;
  link?: string;
  qr_svg?: string | null;
  assistant: {
    model: string | null;
    busy: boolean;
    pending: boolean;
    messages: number;
    error: string | null;
    gateway: boolean;
    tools: Tools;
  };
};

const POLL_MS = 2500;
const message = (reason: unknown) => (reason instanceof Error ? reason.message : String(reason));

/** Keeps only a state the sheet can draw. */
export function normalizePhone(value: unknown): PhoneState | null {
  if (typeof value !== "object" || value === null) return null;
  const state = value as Partial<PhoneState>;
  if (!["none", "creating", "waiting", "paired"].includes(state.status as string)) return null;
  if (typeof state.assistant !== "object" || state.assistant === null) return null;
  return state as PhoneState;
}

/** The QR as an image: the SVG the node drew, never inserted as markup. */
function qrSource(svg: string): string {
  return `data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg)}`;
}

/**
 * Pairs the operator's phone with this node's Ghostly: a QR of a new chat
 * invite, then the state of the phone and of the POM assistant that answers
 * it (the model and the POM's tools over MCP).
 */
export function PhoneSheet({ onClose, top = false }: { onClose: () => void; top?: boolean }) {
  const { t, locale } = usePluginI18n();
  const [state, setState] = useState<PhoneState | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [models, setModels] = useState<string[]>([]);
  const [copied, setCopied] = useState(false);

  const load = useCallback(() => {
    rpc<unknown>("phone").then(
      (reply) => {
        const next = normalizePhone(reply);
        if (next) setState(next);
      },
      (reason) => setError(message(reason)),
    );
  }, []);
  useEffect(() => {
    load();
    const timer = window.setInterval(load, POLL_MS);
    return () => window.clearInterval(timer);
  }, [load]);
  const admin = state?.admin === true;
  useEffect(() => {
    if (!admin) return;
    rpc<{ models?: string[] }>("phone.models").then(
      (reply) => setModels(Array.isArray(reply.models) ? reply.models : []),
      () => setModels([]),
    );
  }, [admin]);

  const act = (op: string, params?: unknown) => {
    setError(null);
    rpc<unknown>(op, params).then((reply) => {
      const next = normalizePhone(reply);
      if (next) setState(next);
    }, (reason) => setError(message(reason)));
  };
  const copy = () => {
    if (!state?.link) return;
    void navigator.clipboard?.writeText(state.link).then(() => {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    });
  };

  const tools = state?.assistant.tools;
  return (
    <aside className={top ? "pb-sheet pb-sheet-top" : "pb-sheet"} role="dialog" aria-label={t("phone.title")}>
      <div className="pb-sheet-head">
        <strong>{t("phone.title")}</strong>
        <button type="button" className="pb-btn pb-btn-outline pb-btn-small" onClick={onClose}>{t("phone.close")}</button>
      </div>
      <p className="pb-sheet-text">{t("phone.intro")}</p>
      {!state ? <p className="pb-sheet-text">{t("state.loading")}</p> : null}
      {state && !state.admin ? <p className="pb-sheet-text">{t("phone.adminOnly")}</p> : null}
      {state && state.admin && !state.ghostly ? <p className="pb-sheet-text">{t("phone.notReady")}</p> : null}

      {state?.admin && state.status === "none" ? (
        <div className="pb-btn-row">
          <button type="button" className="pb-btn pb-btn-accent" disabled={!state.ghostly}
            onClick={() => act("phone.pair", { language: locale ?? "en" })}>{t("phone.pair")}</button>
        </div>
      ) : null}

      {state?.status === "creating" ? <p className="pb-sheet-text">{t("phone.creating")}</p> : null}

      {state?.admin && state.status === "waiting" ? (
        <div className="pb-phone-invite">
          {state.qr_svg ? <img className="pb-qr" src={qrSource(state.qr_svg)} alt={t("phone.qrAlt")} /> : null}
          <ol className="pb-phone-steps">
            <li>{t("phone.step1")}</li>
            <li>{t("phone.step2")}</li>
            <li>{t("phone.step3")}</li>
          </ol>
          <div className="pb-btn-row">
            <button type="button" className="pb-btn pb-btn-outline pb-btn-small" onClick={copy}>
              {copied ? t("phone.copied") : t("phone.copy")}
            </button>
            <button type="button" className="pb-btn pb-btn-outline pb-btn-small" onClick={() => act("phone.unpair")}>{t("phone.cancel")}</button>
          </div>
          <p className="pb-sheet-note">{t("phone.secret")}</p>
        </div>
      ) : null}

      {state?.status === "paired" ? (
        <div className="pb-phone-paired">
          <p>
            <span className={state.live ? "pb-dot pb-dot-on" : "pb-dot"} aria-hidden="true" />
            {t("phone.pairedWith", { name: state.name ?? t("phone.unnamed") })}
            {" · "}
            {state.live ? t("phone.online") : t("phone.offline")}
          </p>
          <dl className="pb-facts">
            <dt>{t("phone.listening")}</dt>
            <dd>{state.listening ? t("phone.yes") : t("phone.no")}</dd>
            <dt>{t("phone.tools")}</dt>
            <dd>
              {tools?.mode === "mcp"
                ? tools.connected ? t("phone.toolsMcp", { count: tools.plugins.length }) : t("phone.toolsConnecting")
                : tools?.mode === "host_api" ? t("phone.toolsHostApi") : t("phone.toolsNone")}
            </dd>
            {state.assistant.busy ? (<><dt>{t("phone.assistant")}</dt><dd>{t("phone.busy")}</dd></>) : null}
          </dl>
          {state.admin ? (
            <label className="pb-field">
              <span>{t("phone.model")}</span>
              <select value={state.assistant.model ?? ""} onChange={(event) => act("phone.model", { model: event.target.value || null })}>
                <option value="">{t("phone.modelDefault")}</option>
                {[...new Set([...(state.assistant.model ? [state.assistant.model] : []), ...models])].map((id) => (
                  <option key={id} value={id}>{id}</option>
                ))}
              </select>
            </label>
          ) : null}
          {state.admin ? (
            <div className="pb-btn-row">
              <button type="button" className="pb-btn pb-btn-outline pb-btn-small" onClick={() => act("phone.unpair")}>{t("phone.unpair")}</button>
            </div>
          ) : null}
        </div>
      ) : null}

      {state?.error ? <p className="pb-error">{state.error}</p> : null}
      {state?.assistant.error ? <p className="pb-error">{state.assistant.error}</p> : null}
      {tools?.error ? <p className="pb-error">{tools.error}</p> : null}
      {error ? <p className="pb-error">{error}</p> : null}
    </aside>
  );
}
