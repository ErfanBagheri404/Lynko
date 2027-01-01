import { useCallback, useEffect, useRef, useState } from "react";
import type { Lang } from "../locales";
import { t as tr } from "../locales";
import type { Preferences } from "./hooks";
import { text as x } from "./strings";

/* Wire cap shared with Android ClipSync.MAX_TEXT_BYTES and Rust
   MAX_CLIP_BYTES. */
const MAX_CLIP_BYTES = 64 * 1024;

export interface ClipBridge {
  invoke<T = unknown>(cmd: string, args?: Record<string, unknown>): Promise<T>;
  on<T = unknown>(event: string, handler: (event: { payload: T }) => void): Promise<() => void>;
}

export interface ClipLink {
  connected: boolean;
  device_id?: string;
  transport?: "wifi" | "usb";
  fallback?: boolean;
}

export interface ClipDevice {
  id: string;
  name: string;
}

export interface ClipItem {
  id: number;
  text: string;
  source: "phone" | "pc";
  at: number;
}

interface LinkEvent {
  t: string;
  d: Record<string, unknown>;
}

type StepStatus = "pending" | "running" | "ok" | "fail";
type Phase = "idle" | "running" | "waiting_phone" | "passed" | "failed";

export interface FirstCopyState {
  phase: Phase;
  step1: StepStatus;
  step2: StepStatus;
  token?: string;
  step1Ms?: number;
  step2Ms?: number;
  /** Already-localised failure line shown under the failing step. */
  error?: string;
}

const IDLE: FirstCopyState = { phase: "idle", step1: "pending", step2: "pending" };

function makeToken(): string {
  const n = new Uint32Array(1);
  try { crypto.getRandomValues(n); } catch { n[0] = Math.floor(Math.random() * 0xffffffff); }
  return `Lynko test ${String(100000 + (n[0] % 900000))}`;
}

function sleep(ms: number) { return new Promise<void>((r) => window.setTimeout(r, ms)); }

function routeLabel(lang: Lang, link: ClipLink): string {
  const t = (k: Parameters<typeof x>[1]) => x(lang, k);
  if (link.transport === "usb") return link.fallback ? t("clipRouteUsbFallback") : t("clipRouteUsb");
  return t("clipRouteWifi");
}

/**
 * First-copy pairing test.
 *
 * 1. PC → phone → PC (fully automatic): write a one-time phrase to the PC
 *    clipboard, send Copy{phrase} over the link, ask Paste, and require the
 *    phone's ClipboardReply AND a fresh read of the PC clipboard to both equal
 *    the phrase. This catches the old swapped copy/paste handlers.
 * 2. Phone → PC (real user copy): wait for an unsolicited clipboard event from
 *    the phone whose text differs from the test phrase, then wait until the
 *    PC clipboard actually reads that text back (the global event handler
 *    writes it). Both steps must pass.
 */
export function useFirstCopyTest(opts: {
  api: ClipBridge;
  lang: Lang;
  link: ClipLink;
  deviceId?: string;
  clipboardEnabled: boolean;
}) {
  const { api, lang, link, deviceId, clipboardEnabled } = opts;
  const [state, setState] = useState<FirstCopyState>(IDLE);
  const genRef = useRef(0);
  const unsubRef = useRef<(() => void) | null>(null);
  const stateRef = useRef(state);
  stateRef.current = state;

  const stops = useCallback(() => {
    genRef.current++;
    try { unsubRef.current?.(); } catch { /* ignore */ }
    unsubRef.current = null;
  }, []);

  useEffect(() => () => stops(), [stops]);

  // A link drop during a run must fail immediately instead of leaving the
  // phone-copy step spinning for 60 seconds.
  useEffect(() => {
    const ph = stateRef.current.phase;
    if (ph !== "running" && ph !== "waiting_phone") return;
    if (link.connected && link.device_id === deviceId) return;
    stops();
    setState((s) => ({
      ...s, phase: "failed",
      step1: s.step1 === "running" ? "fail" : s.step1,
      step2: s.step2 === "running" ? "fail" : s.step2,
      error: x(lang, "clipTestLinkDropped"),
    }));
  }, [link.connected, link.device_id, deviceId, lang, stops]);

  const start = useCallback(async () => {
    stops();
    const gen = genRef.current;
    if (!clipboardEnabled || !link.connected || link.device_id !== deviceId) {
      setState({
        ...IDLE, phase: "failed", step1: "fail",
        error: x(lang, !clipboardEnabled ? "clipTestNeedClipboard" : "clipTestNeedLink"),
      });
      return;
    }
    const token = makeToken();
    let replyWaiter: ((ev: LinkEvent) => void) | null = null;
    let pushWaiter: ((ev: LinkEvent) => void) | null = null;
    let replyRecvAt = 0;
    let pushRecvAt = 0;

    const unsub = await api.on<LinkEvent>("link_event", ({ payload: ev }) => {
      if (genRef.current !== gen) return;
      if (ev.t === "clipboard_reply" && replyWaiter) {
        replyRecvAt = performance.now();
        const w = replyWaiter; replyWaiter = null; w(ev);
      } else if (ev.t === "clipboard" && pushWaiter) {
        pushRecvAt = performance.now();
        const w = pushWaiter; pushWaiter = null; w(ev);
      }
    });
    if (genRef.current !== gen) { unsub(); return; }
    unsubRef.current = unsub;

    const awaitEvent = (kind: "clipboard_reply" | "clipboard", timeoutMs: number, filter?: (text: string) => boolean) =>
      new Promise<LinkEvent | null>((resolve) => {
        const clear = () => {
          window.clearTimeout(timer);
          if (kind === "clipboard_reply") replyWaiter = null; else pushWaiter = null;
        };
        const timer = window.setTimeout(() => { clear(); resolve(null); }, timeoutMs);
        const handler = (ev: LinkEvent) => {
          if (genRef.current !== gen) { clear(); resolve(null); return; }
          const text = typeof ev.d?.text === "string" ? ev.d.text : "";
          if (!text || (filter && !filter(text))) return;
          clear();
          resolve(ev);
        };
        if (kind === "clipboard_reply") replyWaiter = handler; else pushWaiter = handler;
      });

    setState({ phase: "running", step1: "running", step2: "pending", token });
    const failStep1 = (reasonKey: Parameters<typeof x>[1]) => {
      stops();
      setState({ phase: "failed", step1: "fail", step2: "pending", token, error: x(lang, reasonKey) });
    };

    try {
      // --- Step 1: PC clipboard → phone clipboard → PC clipboard ---------
      const replyPromise = awaitEvent("clipboard_reply", 6000);
      await api.invoke("set_pc_clipboard", { text: token });
      const pcBefore = await api.invoke<string>("get_pc_clipboard");
      if (pcBefore !== token) { replyPromise.catch(() => {}); failStep1("clipTestPcMismatch"); return; }
      const t1 = performance.now();
      await api.invoke("send_copy", { text: token });
      await sleep(200);
      await api.invoke("request_paste");
      const reply = await replyPromise;
      if (genRef.current !== gen) return;
      if (!reply) { failStep1("clipTestNoReply"); return; }
      const returned = typeof reply.d.text === "string" ? reply.d.text : "";
      if (returned !== token) {
        stops();
        setState({
          phase: "failed", step1: "fail", step2: "pending", token,
          error: `${x(lang, "clipTestWrongReply")}: “${returned.slice(0, 48)}”`,
        });
        return;
      }
      const step1Ms = Math.max(0, Math.round(replyRecvAt - t1));
      // Read the PC clipboard again after the phone confirmed; the phrase must
      // still be there and intact.
      const pcAfter = await api.invoke<string>("get_pc_clipboard");
      if (pcAfter !== token) { failStep1("clipTestPcMismatch"); return; }

      // --- Step 2: first real copy on the phone --------------------------
      setState({ phase: "waiting_phone", step1: "ok", step2: "running", token, step1Ms });
      const pushPromise = awaitEvent("clipboard", 60_000, (text) => text !== token);
      const pushed = await pushPromise;
      if (genRef.current !== gen) return;
      if (!pushed) {
        setState({
          phase: "failed", step1: "ok", step2: "fail", token, step1Ms,
          error: x(lang, "clipTestStep2Fail"),
        });
        return;
      }
      const pushedText = String(pushed.d.text ?? "");
      // The App-level clipboard listener writes the phone text to the PC
      // clipboard. Wait (briefly) for that write to become readable.
      let pcRead = "";
      const deadline = performance.now() + 1500;
      while (performance.now() < deadline) {
        try { pcRead = await api.invoke<string>("get_pc_clipboard"); } catch { pcRead = ""; }
        if (pcRead === pushedText) break;
        await sleep(50);
      }
      if (genRef.current !== gen) return;
      if (pcRead !== pushedText) {
        setState({
          phase: "failed", step1: "ok", step2: "fail", token, step1Ms,
          error: x(lang, "clipTestPhoneCopyNotApplied"),
        });
        return;
      }
      const step2Ms = Math.max(0, Math.round(performance.now() - pushRecvAt));
      stops();
      setState({ phase: "passed", step1: "ok", step2: "ok", token, step1Ms, step2Ms });
    } catch (e) {
      if (genRef.current !== gen) return;
      stops();
      setState((s) => ({
        ...s, phase: "failed",
        step1: s.step1 === "running" ? "fail" : s.step1,
        step2: s.step2 === "running" ? "fail" : s.step2,
        error: String(e),
      }));
    }
  }, [api, lang, link.connected, link.device_id, deviceId, clipboardEnabled, stops]);

  const reset = useCallback(() => { stops(); setState(IDLE); }, [stops]);
  return { state, start, reset, route: routeLabel(lang, link) };
}

function StepRow({ label, status, detail }: { label: string; status: StepStatus; detail?: string }) {
  const mark = status === "ok" ? "✓" : status === "fail" ? "✗" : status === "running" ? "…" : "·";
  return (
    <div className={`clip-step ${status}`}>
      <span className="clip-step-mark" aria-hidden="true">{mark}</span>
      <div className="clip-step-body">
        <div className="clip-step-label">{label}</div>
        {detail && <div className="clip-step-detail">{detail}</div>}
      </div>
    </div>
  );
}

/** The two-step checklist shared by the pairing modal and the Clipboard view. */
export function FirstCopySteps({ lang, state, route }: { lang: Lang; state: FirstCopyState; route: string }) {
  const t = (k: Parameters<typeof x>[1]) => x(lang, k);
  const step1Detail =
    state.step1 === "ok" ? t("clipTestStep1Ok").replace("{ms}", String(state.step1Ms ?? 0))
    : state.step1 === "fail" ? (state.error ?? t("clipTestStep1Fail").replace("{reason}", "—"))
    : state.step1 === "running" ? t("clipTestStep1Running") : undefined;
  const step2Detail =
    state.step2 === "ok" ? t("clipTestStep2Ok").replace("{ms}", String(state.step2Ms ?? 0))
    : state.step2 === "fail" ? (state.step1 === "ok" && state.error ? state.error : t("clipTestStep2Fail"))
    : state.step2 === "running" ? t("clipTestStep2Waiting")
    : state.step2 === "pending" ? undefined : undefined;
  return (
    <div className="clip-steps">
      <StepRow label={t("clipTestStep1")} status={state.step1} detail={step1Detail} />
      <StepRow label={t("clipTestStep2")} status={state.step2} detail={step2Detail} />
      {state.token && (state.step1 === "running" || state.phase === "waiting_phone") && (
        <div className="clip-token">
          <span>{t("clipTestTokenLabel")}</span>
          <code>{state.token}</code>
        </div>
      )}
      {state.phase === "passed" && (
        <div className="clip-result ok">{t("clipTestPass").replace("{route}", route)}</div>
      )}
    </div>
  );
}

/**
 * Post-pairing modal: runs the two-step test as soon as the phone's link is
 * up, with explicit pass/fail and Retry / Skip. Closing never blocks the user.
 */
export function ClipboardFirstCopyModal(props: {
  api: ClipBridge;
  lang: Lang;
  link: ClipLink;
  device: ClipDevice;
  clipboardEnabled: boolean;
  onClose: () => void;
  onOpenClipboard: () => void;
  onOpenSettings: () => void;
}) {
  const { api, lang, link, device, clipboardEnabled, onClose, onOpenClipboard, onOpenSettings } = props;
  const T = (k: string) => tr(lang, "desktop", k);
  const t = (k: Parameters<typeof x>[1]) => x(lang, k);
  const test = useFirstCopyTest({ api, lang, link, deviceId: device.id, clipboardEnabled });
  const startedRef = useRef(false);
  const [slow, setSlow] = useState(false);

  const linkedToThis = link.connected && link.device_id === device.id;
  useEffect(() => {
    if (!clipboardEnabled || !linkedToThis || startedRef.current || test.state.phase !== "idle") return;
    startedRef.current = true;
    void test.start();
  }, [clipboardEnabled, linkedToThis, test.state.phase, test.start]);

  useEffect(() => {
    if (!clipboardEnabled || linkedToThis) return;
    if (test.state.phase !== "idle") return;
    const id = window.setTimeout(() => setSlow(true), 8000);
    return () => window.clearTimeout(id);
  }, [clipboardEnabled, linkedToThis, test.state.phase]);

  const retry = () => { startedRef.current = true; setSlow(false); void test.start(); };
  const phase = test.state.phase;
  const running = phase === "running" || phase === "waiting_phone";

  return (
    <div className="modal-overlay">
      <div className="modal clip-test-modal" role="dialog" aria-modal="true" aria-label={t("clipTestTitle")}>
        <h2>{t("clipTestTitle")}</h2>
        <p className="desc">{t("clipTestPairingIntro").replace("{name}", device.name)}</p>
        {!clipboardEnabled ? (
          <>
            <div className="clip-warning">{t("clipTestNeedClipboard")}</div>
            <div className="modal-actions">
              <button className="btn ghost" onClick={onClose}>{T("close")}</button>
              <button className="btn primary" onClick={onOpenSettings}>{t("clipOpenSettings")}</button>
            </div>
          </>
        ) : !linkedToThis && phase === "idle" ? (
          <>
            <div className="clip-step running">
              <span className="clip-step-mark" aria-hidden="true">…</span>
              <div className="clip-step-body">
                <div className="clip-step-label">{t("clipTestWaitingLink").replace("{name}", device.name)}</div>
                {slow && <div className="clip-step-detail">{t("clipTestNeedLink")}</div>}
              </div>
            </div>
            <div className="modal-actions">
              <button className="btn ghost" onClick={onClose}>{t("clipTestSkip")}</button>
              {slow && <button className="btn" onClick={() => void api.invoke("connect", { deviceId: device.id }).catch(() => {})}>{t("clipTestReconnect")}</button>}
            </div>
          </>
        ) : (
          <>
            <FirstCopySteps lang={lang} state={test.state} route={test.route} />
            <p className="clip-hint">{t("clipAndroidHint")}</p>
            <div className="clip-warning">{t("clipWarning")}</div>
            <div className="modal-actions">
              {phase === "passed" ? (
                <>
                  <button className="btn ghost" onClick={retry}>{t("clipTestAgain")}</button>
                  <button className="btn primary" onClick={onOpenClipboard}>{T("nav_clipboard")}</button>
                  <button className="btn" onClick={onClose}>{t("clipTestDone")}</button>
                </>
              ) : running || phase === "idle" ? (
                <button className="btn ghost" onClick={onClose}>{t("clipTestSkip")}</button>
              ) : (
                <>
                  <button className="btn ghost" onClick={onClose}>{t("clipTestSkip")}</button>
                  <button className="btn primary" onClick={retry} autoFocus>{t("clipTestRetry")}</button>
                </>
              )}
            </div>
          </>
        )}
      </div>
    </div>
  );
}

/** Clipboard view: trust warning, link route, first-copy test, explicit
 *  send/pull, and history. Phone→PC copies are applied automatically by the
 *  App-level link listener; PC→phone stays explicit (button) so passwords and
 *  OTPs copied on the desktop are never broadcast without intent. */
export function ClipboardPanel(props: {
  api: ClipBridge;
  lang: Lang;
  link: ClipLink;
  device: ClipDevice | null;
  prefs: Preferences;
  updatePrefs: (patch: Partial<Preferences>) => void;
  clipItems: ClipItem[];
  copyText: (text: string) => Promise<void>;
  toast: (msg: string, kind?: "info" | "ok" | "err") => void;
}) {
  const { api, lang, link, device, prefs, updatePrefs, clipItems, copyText, toast } = props;
  const T = (k: string) => tr(lang, "desktop", k);
  const t = (k: Parameters<typeof x>[1]) => x(lang, k);
  const [draft, setDraft] = useState("");
  const [sending, setSending] = useState(false);
  const [pulling, setPulling] = useState(false);
  const test = useFirstCopyTest({ api, lang, link, deviceId: link.device_id, clipboardEnabled: prefs.clipboard });
  const linked = link.connected && !!link.device_id;
  const running = test.state.phase === "running" || test.state.phase === "waiting_phone";

  const send = async () => {
    if (!draft.trim() || sending) return;
    if (new TextEncoder().encode(draft).length > MAX_CLIP_BYTES) {
      toast(t("clipTooLarge"), "err");
      return;
    }
    setSending(true);
    try {
      await api.invoke("send_copy", { text: draft });
      toast(T("clipboard_sent"), "ok");
      setDraft("");
    } catch (e) { toast(t("clipSendFailed").replace("{e}", String(e)), "err"); }
    finally { setSending(false); }
  };

  const pull = async () => {
    if (pulling) return;
    setPulling(true);
    try {
      await api.invoke("request_paste");
      toast(T("pulling_clipboard"), "info");
    } catch (e) { toast(t("clipPullFailed").replace("{e}", String(e)), "err"); }
    finally { setPulling(false); }
  };

  const route = link.transport === "usb"
    ? (link.fallback ? t("clipRouteUsbFallback") : t("clipRouteUsb"))
    : t("clipRouteWifi");

  return (
    <div className="view clipboard-view">
      <div className="pagehead">
        <h1>{T("clipboard_title")}</h1>
        <p className="sub">{T("clipboard_sub")}</p>
      </div>

      <div className="clip-warning" role="note">{t("clipWarning")}</div>

      {!prefs.clipboard ? (
        <div className="card">
          <h2>{T("clipboard_title")}</h2>
          <p className="desc">{t("clipTestNeedClipboard")}</p>
          <div className="card-actions">
            <button className="btn primary" onClick={() => updatePrefs({ clipboard: true })}>{t("clipEnable")}</button>
          </div>
        </div>
      ) : (
        <>
          <div className="card clip-test-card">
            <div className="clip-card-head">
              <h2>{t("clipTestTitle")}</h2>
              <span className={link.transport === "usb" ? "chip usb" : "chip"}>
                {linked ? route : T("not_connected")}
              </span>
            </div>
            <p className="desc">
              {linked && device
                ? t("clipTestIntro").replace("{name}", device.name)
                : t("clipTestNeedLink")}
            </p>
            <p className="clip-hint">{t("clipAndroidHint")}</p>
            {(test.state.phase !== "idle" || running) && (
              <FirstCopySteps lang={lang} state={test.state} route={test.route} />
            )}
            <div className="card-actions">
              {!linked ? (
                <button className="btn primary" disabled>{t("clipTestRun")}</button>
              ) : running ? (
                <span className="clip-inline-note">{t("clipTestStep2WaitingShort")}</span>
              ) : test.state.phase === "passed" ? (
                <button className="btn" onClick={() => void test.start()}>{t("clipTestAgain")}</button>
              ) : (
                <button className="btn primary" onClick={() => void test.start()}>
                  {test.state.phase === "failed" ? t("clipTestRetry") : t("clipTestRun")}
                </button>
              )}
            </div>
          </div>

          <div className="clip-grid">
            <div className="card">
              <h2>{T("send_to_phone")}</h2>
              <div className="field">
                <textarea
                  rows={4}
                  value={draft}
                  placeholder={T("paste_placeholder")}
                  onChange={(e) => setDraft(e.target.value)}
                  disabled={!linked}
                />
              </div>
              <div className="card-actions">
                <button className="btn primary" onClick={() => void send()} disabled={!linked || sending || !draft.trim()}>
                  {sending ? "…" : T("send_to_phone")}
                </button>
                <button className="btn" onClick={() => void pull()} disabled={!linked || pulling}>
                  {pulling ? "…" : t("clipPull")}
                </button>
              </div>
            </div>

            <div className="card">
              <h2>{t("shareHistory")}</h2>
              <div className="clip-history">
                {clipItems.length === 0 ? (
                  <div className="empty-inline">{t("clipHistoryEmpty")}</div>
                ) : (
                  clipItems.map((it) => (
                    <button key={it.id} className="clip-row" onClick={() => void copyText(it.text)} title={T("copy")}>
                      <span className="clip-text">{it.text}</span>
                      <span className="mono">{it.source === "phone" ? t("clipFromPhone") : t("clipFromPc")}</span>
                    </button>
                  ))
                )}
              </div>
            </div>
          </div>
        </>
      )}
    </div>
  );
}
