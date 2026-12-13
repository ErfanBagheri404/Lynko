import { useEffect, useRef, useState } from 'react';
import type { Lang } from '../locales';
import { text, type EnhancementKey } from './strings';

/* Phone panel: SMS, call log, media, gallery and the ring command.
   The phone answers a one-shot command with a `link_event`, so each tab keeps
   its own snapshot and never polls the transport (media polls once per 2s
   because there is no position-change event). */

type Unsub = () => void;
interface Thread { id: number; address: string; name: string; snippet: string; ts: number; unread?: number }
interface Msg { id: number; address: string; name: string; body: string; ts: number; outgoing: boolean }
interface Call { id: number; number: string; name: string; ts: number; kind: string; duration: number }
interface Media { playing: boolean; title: string; artist: string; album: string; app: string; position: number; duration: number }
interface Photo { id: string; name: string; mime: string; size: number; width: number; height: number; ts: number }
interface Caps { messages?: boolean; calls?: boolean; media?: boolean; photos?: boolean; ring?: boolean }
const unreadOf = (n?: number) => (n && n > 0 ? (n > 99 ? '99+' : String(n)) : '');

type Tab = 'messages' | 'calls' | 'media' | 'photos';
const S = {
  phone:'phoneNav', messages:'phoneMessages', calls:'phoneCalls', media:'phoneMedia', photos:'phonePhotos',
  ring:'phoneRing', ringStop:'phoneRingStop', send:'phoneSend', compose:'phoneCompose', back:'phoneBack',
  noThreads:'phoneThreadEmpty', noCalls:'phoneCallEmpty', noMedia:'phoneMediaEmpty', noPhotos:'phonePhotoEmpty', more:'phoneMore',
  save:'phoneSave', saved:'phoneSave', close:'phoneClose', prev:'phonePrev', next:'phoneNext',
  play:'phonePlay', pause:'phonePause', call:'phoneCall', notConnected:'phoneNotConnected',
  noGrant:'phoneNoGrant', offline:'phoneOffline',
  in:'phoneKindIncoming', out:'phoneKindOutgoing', missed:'phoneKindMissed',
  rejected:'phoneKindRejected', blocked:'phoneKindBlocked', voicemail:'phoneKindVoicemail',
  ringing:'phoneRinging', inCall:'phoneInCall',
} as const satisfies Record<string, EnhancementKey>;
const t = (lang: Lang, k: keyof typeof S) => text(lang, S[k]);
const at = (ts: number, lang: Lang) => new Date(ts).toLocaleString(lang, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' });
const dur = (s: number) => Number.isFinite(s) ? `${Math.max(0, Math.floor(s / 60))}:${String(Math.max(0, Math.floor(s % 60))).padStart(2, '0')}` : '0:00';
type Kind = 'in' | 'out' | 'missed' | 'rejected' | 'blocked' | 'voicemail';
/* Android reports BLOCKED_TYPE separately from REJECTED_TYPE; keep them apart
   so the log matches the six types the phone side can emit. */
const kindOf = (k: string): Kind => (k === 'out' ? 'out' : k === 'missed' ? 'missed' : k === 'voicemail' ? 'voicemail' : k === 'rejected' ? 'rejected' : k === 'blocked' ? 'blocked' : 'in');
const MSG_PAGE = 80, PHOTO_PAGE = 60;

export function PhoneView({ lang, connected, caps, invoke, on, toast }: {
  lang: Lang; connected: boolean; caps?: Caps;
  invoke: (cmd: string, args?: Record<string, unknown>) => Promise<unknown>;
  on: (name: string, fn: (e: { payload: unknown }) => void) => Promise<Unsub>;
  toast: (msg: string, kind?: 'ok' | 'err' | 'info') => void;
}) {
  const [tab, setTab] = useState<Tab>('messages');
  const [threads, setThreads] = useState<Thread[]>([]);
  const [thread, setThread] = useState<Thread | null>(null);
  const [msgs, setMsgs] = useState<Msg[]>([]);
  const [draft, setDraft] = useState('');
  const [calls, setCalls] = useState<Call[]>([]);
  const [media, setMedia] = useState<Media | null>(null);
  const [photos, setPhotos] = useState<Photo[]>([]);
  const [photoTotal, setPhotoTotal] = useState(0);
  const [thumbs, setThumbs] = useState<Record<string, string>>({});
  const [big, setBig] = useState<{ id: string; url: string } | null>(null);
  const [ringing, setRinging] = useState(false);
  const [sending, setSending] = useState(false);
  const [callState, setCallState] = useState<{ state: string; name: string; number: string } | null>(null);
  const [facts, setFacts] = useState<{ model: string; wifi: string; ip: string } | null>(null);
  const threadId = useRef<number | null>(null);
  const photoFrom = useRef(0);
  /* A failed send restores its body to the recipient it was addressed to,
     never into whichever thread happens to be open when the error lands. */
  const pending = useRef<Record<string, string>>({});
  const drafts = useRef<Record<string, string>>({});
  const openAddress = useRef('');
  const asked = useRef<Set<string>>(new Set());
  const askedThumbs = useRef<Set<string>>(new Set());

  useEffect(() => {
    const unsubs: Unsub[] = [];
    let live = true;
    void on('link_event', (e) => {
      const { t: kind, d } = e.payload as { t: string; d: Record<string, unknown> };
      switch (kind) {
        case 'sms_threads': setThreads((d.items as Thread[]) ?? []); break;
        case 'sms_messages':
          if (threadId.current !== null && d.thread_id === threadId.current) setMsgs((d.items as Msg[]) ?? []);
          break;
        case 'sms_incoming': {
          const th = d.thread as Thread;
          setThreads((list) => [th, ...list.filter((x) => x.id !== th.id)]);
          if (threadId.current === th.id) setMsgs((list) => [...list, d.message as Msg]);
          break;
        }
        case 'sms_sent': {
          const addr = String(d.address ?? '');
          const body = pending.current[addr] ?? '';
          if (d.ok !== true) {
            toast(String(d.error ?? 'Send failed'), 'err');
            setSending(false);
            if (body) {
              drafts.current[addr] = body;
              if (openAddress.current === addr) setDraft((cur) => cur || body);
            }
          } else {
            delete pending.current[addr];
            delete drafts.current[addr];
            setSending(false);
            if (threadId.current !== null) void invoke('sms_messages', { threadId: threadId.current, limit: MSG_PAGE }).catch(() => {});
          }
          break;
        }
        case 'call_log': setCalls((d.items as Call[]) ?? []); break;
        case 'call_state': {
          // Only telephony states move the header. call_action answers
          // ("dialing", "dialer opened", "ended", errors) ride the same event;
          // treating them as state would either freeze a stale line or clear a
          // live call that has not gone idle yet.
          const st = String(d.state ?? '');
          if (st === 'ringing' || st === 'offhook') {
            setCallState({ state: st, name: String(d.name ?? ''), number: String(d.number ?? '') });
          } else if (st === 'idle') setCallState(null);
          break;
        }
        case 'media_state': setMedia(d as unknown as Media); break;
        case 'photos': {
          const items = (d.items as Photo[]) ?? [];
          setPhotoTotal(Number(d.total ?? items.length));
          if (photoFrom.current > 0) setPhotos((list) => {
            const have = new Set(list.map((p) => p.id));
            return [...list, ...items.filter((p) => !have.has(p.id))];
          });
          else setPhotos(items);
          photoFrom.current = 0;
          break;
        }
        case 'photo_data': {
          const b64 = String(d.data_b64 ?? '');
          if (d.error || !b64) break;
          const id = String(d.id ?? '');
          const url = `data:${String(d.mime || 'image/jpeg')};base64,${b64}`;
          if (d.full) setBig({ id, url }); else setThumbs((m) => ({ ...m, [id]: url }));
          break;
        }
        case 'ring_state': setRinging(d.on === true); break;
        /* One-shot answer to device_info: fills the header line while idle. */
        case 'device_info':
          setFacts({ model: String(d.model ?? ''), wifi: String(d.wifi ?? ''), ip: String(d.ip ?? '') });
          break;
      }
    }).then((u) => { if (live) unsubs.push(u); else u(); });
    return () => { live = false; unsubs.forEach((u) => u()); };
  }, [invoke, on, toast]);

  /* A new link starts empty: drop the memo so every tab refetches after a
     reconnect instead of showing the snapshot from before the drop. */
  useEffect(() => { if (!connected) { asked.current.clear(); setSending(false); } }, [connected]);

  /* Load a tab's data when it opens, once per link. */
  useEffect(() => {
    if (!connected) return;
    const ask = (key: string, cmd: string, args?: Record<string, unknown>) => {
      if (asked.current.has(key)) return;
      asked.current.add(key);
      void invoke(cmd, args).catch(() => asked.current.delete(key));
    };
    ask('facts', 'device_info');
    if (tab === 'messages') ask('threads', 'sms_threads');
    if (tab === 'calls') ask('calls', 'call_log', { limit: 50 });
    if (tab === 'media') ask('media', 'media_get');
    if (tab === 'photos') ask('photos:0', 'photo_list', { offset: 0, limit: PHOTO_PAGE });
    if (tab !== 'media') return;
    const id = setInterval(() => { void invoke('media_get').catch(() => {}); }, 2000);
    return () => clearInterval(id);
  }, [tab, connected, invoke]);

  /* Thumbnails arrive one image per event; ask only for ones still missing. */
  useEffect(() => {
    if (tab !== 'photos' || !connected) return;
    photos.filter((p) => !thumbs[p.id] && !askedThumbs.current.has(p.id)).slice(0, 8).forEach((p) => {
      askedThumbs.current.add(p.id);
      void invoke('photo_fetch', { id: p.id, full: false }).catch(() => askedThumbs.current.delete(p.id));
    });
  }, [tab, connected, photos, thumbs, invoke]);

  const openThread = (th: Thread) => {
    setThread(th); threadId.current = th.id; setMsgs([]);
    openAddress.current = th.address;
    setDraft(drafts.current[th.address] ?? '');
    // Phone clears the thread's unread on read; mirror it here so the badge
    // does not survive a tap while the list is still the stale snapshot.
    if (th.unread) setThreads((list) => list.map((x) => (x.id === th.id ? { ...x, unread: 0 } : x)));
    void invoke('sms_messages', { threadId: th.id, limit: MSG_PAGE }).catch((e) => toast(String(e), 'err'));
  };
  const reply = () => {
    const body = draft.trim();
    if (!body || !thread || sending) return;
    const addr = thread.address;
    pending.current[addr] = body;
    setSending(true);
    void invoke('sms_send', { address: addr, body }).catch((e) => {
      toast(String(e), 'err');
      setSending(false);
      drafts.current[addr] = body;
      if (openAddress.current === addr) setDraft((cur) => cur || body);
    });
    setDraft('');
  };
  const ring = (next: boolean) => {
    setRinging(next);
    void invoke('ring_phone', { on: next }).catch((e) => { setRinging(!next); toast(String(e), 'err'); });
  };
  const saveBig = async () => {
    if (!big) return;
    try {
      await invoke('save_photo', { name: big.id || 'photo.jpg', dataB64: big.url.split(',')[1] ?? '' });
      toast(t(lang, 'saved'), 'ok');
    } catch (e) { toast(String(e), 'err'); }
  };
  const denied = (k: keyof Caps) => caps?.[k] === false;
  const send = (cmd: string, args?: Record<string, unknown>) => {
    void invoke(cmd, args).catch((e) => toast(String(e), 'err'));
  };

  const panel = (() => {
    if (tab === 'messages') {
      if (denied('messages')) return <p className="empty-inline">{t(lang, 'noGrant')}</p>;
      if (!thread) return (
        <div className="card">
          {threads.length === 0 ? <p className="empty-inline">{t(lang, 'noThreads')}</p> : threads.map((th) => (
            <button className="set-row phone-row" key={th.id} onClick={() => openThread(th)}>
              <div className="what"><strong dir="auto">{th.name || th.address}</strong><span dir="auto">{th.snippet}</span></div>
              <div className="row">
                {unreadOf(th.unread) && <span className="rail-badge">{unreadOf(th.unread)}</span>}
                {at(th.ts, lang)}
              </div>
            </button>
          ))}
        </div>
      );
      return (
        <div className="card">
          <div className="set-row">
            <div className="what"><strong dir="auto">{thread.name || thread.address}</strong></div>
            <div className="row"><button className="btn sm ghost" onClick={() => { setThread(null); threadId.current = null; openAddress.current = ''; }}>{t(lang, 'back')}</button></div>
          </div>
          <div className="phone-msgs">
            {msgs.map((m) => (
              <div className={m.outgoing ? 'phone-msg out' : 'phone-msg'} key={m.id}>
                <div className="bubble" dir="auto">{m.body}</div>
                <time dateTime={new Date(m.ts).toISOString()}>{at(m.ts, lang)}</time>
              </div>
            ))}
          </div>
          <form className="privacy-form" onSubmit={(e) => { e.preventDefault(); reply(); }}>
            <label className="field"><input dir="auto" value={draft} onChange={(e) => setDraft(e.target.value)} placeholder={t(lang, 'compose')} /></label>
            <button className="btn sm" disabled={!draft.trim() || sending}>{t(lang, 'send')}</button>
          </form>
        </div>
      );
    }
    if (tab === 'calls') {
      if (denied('calls')) return <p className="empty-inline">{t(lang, 'noGrant')}</p>;
      return (
        <div className="card">
          {calls.length === 0 ? <p className="empty-inline">{t(lang, 'noCalls')}</p> : calls.map((c) => (
            <div className="set-row" key={c.id}>
              <div className="what"><strong dir="auto">{c.name || c.number}</strong>
                <span>{t(lang, kindOf(c.kind))}{c.duration ? ` · ${dur(c.duration)}` : ''} · {at(c.ts, lang)}</span></div>
              <div className="row"><button className="btn sm" disabled={!connected} onClick={() => send('call_action', { action: 'dial', number: c.number })}>{t(lang, 'call')}</button></div>
            </div>
          ))}
        </div>
      );
    }
    if (tab === 'media') {
      if (denied('media')) return <p className="empty-inline">{t(lang, 'noGrant')}</p>;
      const m = media;
      if (!m?.title && !m?.artist) return <div className="card"><p className="empty-inline">{t(lang, 'noMedia')}</p></div>;
      return (
        <div className="card">
          <div className="set-row"><div className="what"><strong dir="auto">{m!.title || m!.app}</strong>
            <span dir="auto">{[m!.artist, m!.album].filter(Boolean).join(' · ')}</span></div></div>
          <div className="phone-bar"><i style={{ width: `${m!.duration ? Math.min(100, (m!.position / m!.duration) * 100) : 0}%` }} /></div>
          <div className="row phone-media">
            <button className="btn sm ghost" onClick={() => send('media_control', { action: 'prev' })}>{t(lang, 'prev')}</button>
            <button className="btn sm" onClick={() => send('media_control', { action: m!.playing ? 'pause' : 'play' })}>{t(lang, m!.playing ? 'pause' : 'play')}</button>
            <button className="btn sm ghost" onClick={() => send('media_control', { action: 'next' })}>{t(lang, 'next')}</button>
            <span>{dur(m!.position / 1000)} / {dur(m!.duration / 1000)}</span>
          </div>
        </div>
      );
    }
    if (denied('photos')) return <p className="empty-inline">{t(lang, 'noGrant')}</p>;
    return (
      <div className="card">
        {photos.length === 0 ? <p className="empty-inline">{t(lang, 'noPhotos')}</p> : (
          <>
            <div className="phone-grid">
            {photos.map((p) => (
              <button key={p.id} onClick={() => send('photo_fetch', { id: p.id, full: true })}
                title={p.name || p.id} aria-label={p.name || p.id}>
                {thumbs[p.id] ? <img src={thumbs[p.id]} alt={p.name} /> : <span>{at(p.ts, lang)}</span>}
              </button>
            ))}
            </div>
            {photos.length < photoTotal && (
              <div className="row">
                <button className="btn sm ghost" onClick={() => {
                  photoFrom.current = photos.length;
                  void invoke('photo_list', { offset: photos.length, limit: PHOTO_PAGE }).catch(() => { photoFrom.current = 0; });
                }}>{t(lang, 'more')}</button>
              </div>
            )}
          </>
        )}
      </div>
    );
  })();

  return (
    <div className="view">
      <div className="pagehead">
        <h1>{t(lang, 'phone')}</h1>
        <p className="sub">{callState
          ? [t(lang, callState.state === 'ringing' ? 'ringing' : 'inCall'), callState.name || callState.number]
              .filter(Boolean).join(' · ')
          : facts ? [facts.model, facts.wifi || facts.ip].filter(Boolean).join(' · ')
          : connected ? '' : t(lang, 'offline')}</p>
      </div>
      <div className="row">
        <button className={ringing ? 'btn sm on' : 'btn sm'} disabled={!connected} onClick={() => ring(!ringing)}>{t(lang, ringing ? 'ringStop' : 'ring')}</button>
      </div>
      <div className="row phone-tabs">
        {(['messages', 'calls', 'media', 'photos'] as const).map((k) => (
          <button key={k} className={tab === k ? 'btn sm on' : 'btn sm ghost'} aria-pressed={tab === k} onClick={() => setTab(k)}>{t(lang, k)}</button>
        ))}
      </div>
      {connected ? panel : <p className="empty-inline">{t(lang, 'notConnected')}</p>}
      {big && (
        <div className="phone-lightbox" role="dialog" aria-modal="true" aria-label={big.id} onClick={() => setBig(null)}>
          <img src={big.url} alt={big.id} onClick={(e) => e.stopPropagation()} />
          <div className="row">
            <button className="btn sm" onClick={(e) => { e.stopPropagation(); void saveBig(); }}>{t(lang, 'save')}</button>
            <button className="btn sm ghost" onClick={(e) => { e.stopPropagation(); setBig(null); }}>{t(lang, 'close')}</button>
          </div>
        </div>
      )}
    </div>
  );
}
