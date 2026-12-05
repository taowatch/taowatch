import { useState, type FormEvent } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { getJson, postJson } from '../lib/api';
import { ago, num, short } from '../lib/format';
import type { ClaimableResponse, DayPoint, NotifySettings, Rule, WalletRow } from '../lib/types';
import { TelegramSettings } from '../components/TelegramSettings';
import { ErrorBox, KeyBar, Loading, Page, Panel } from '../components/ui';

const METRICS: [Rule['metric'], string, Rule['unit'][]][] = [
  ['claimable_real_delta', 'claimable real Δ (vs previous daily point)', ['tao']],
  ['claimable_level', 'claimable level', ['tao']],
  ['days_since_claim', 'days since last claim', ['days']],
  ['total_change_24h', 'total balance change (24 h)', ['tao']],
  ['stake_removed', 'stake removed', ['tao']],
  ['source_offline', 'data source offline or lagging', ['blocks']],
];
/** Metrics that can be limited to one validator. */
const HOTKEY_METRICS: Rule['metric'][] = ['claimable_level', 'claimable_real_delta', 'days_since_claim', 'stake_removed'];
/** Each validator on its own: fires when any single position crosses the threshold. */
const ANY = '*';
const metricText = (m: Rule['metric']) => METRICS.find((x) => x[0] === m)?.[1] ?? m;
const unitText = (u: Rule['unit']) => ({ pct: '%', tao: 'τ', days: 'days', blocks: 'blocks' })[u];

async function send(method: string, path: string, body?: unknown) {
  const res = await fetch(path, { method, credentials: 'same-origin', headers: body ? { 'Content-Type': 'application/json' } : undefined, body: body ? JSON.stringify(body) : undefined });
  if (!res.ok) throw new Error(((await res.json().catch(() => ({}))) as { error?: string }).error ?? res.statusText);
}

/** Days on which a claimable rule would have fired, evaluated on real history. */
function fires(r: Pick<Rule, 'metric' | 'op' | 'threshold' | 'unit'>, days: DayPoint[]): { day: string; value: string }[] {
  const t = Number(r.threshold);
  const out: { day: string; value: string }[] = [];
  days.forEach((d, i) => {
    const prev = days[i - 1];
    let v: number | null = null;
    if (r.metric === 'claimable_real_delta' && d.real_delta !== null) {
      const rd = Number(d.real_delta);
      v = r.unit === 'pct' ? (prev && (num(prev.claimable) ?? 0) > 0 ? (rd / Number(prev.claimable)) * 100 : null) : rd;
    } else if (r.metric === 'claimable_level' && d.claimable !== null) {
      // only when it first crosses
      const now = Number(d.claimable);
      const before = prev ? num(prev.claimable) : null;
      const crossed = r.op === 'above' ? now > t && (before === null || before <= t) : now < t && (before === null || before >= t);
      if (crossed) out.push({ day: d.day, value: `${now.toFixed(4)} τ` });
      return;
    }
    if (v === null) return;
    if ((r.op === 'below' && v < t) || (r.op === 'above' && v > t)) out.push({ day: d.day, value: r.unit === 'pct' ? `${v.toFixed(1)}%` : `${v.toFixed(4)} τ` });
  });
  return out;
}

export function Alerts() {
  const qc = useQueryClient();
  const rules = useQuery({ queryKey: ['alerts'], queryFn: () => getJson<Rule[]>('/api/alerts') });
  const wallets = useQuery({ queryKey: ['wallets'], queryFn: () => getJson<WalletRow[]>('/api/wallets') });
  const hist = useQuery({ queryKey: ['claimable', 'all', 'all'], queryFn: () => getJson<ClaimableResponse>('/api/claimable?wallet=all&range=all') });
  const [form, setForm] = useState<{ metric: Rule['metric']; op: Rule['op']; threshold: string; unit: Rule['unit']; wallet: string; hotkey: string } | null>(null);

  const refresh = () => void qc.invalidateQueries({ queryKey: ['alerts'] });
  const create = useMutation({
    mutationFn: () => postJson<Rule>('/api/alerts', { metric: form!.metric, op: form!.op, threshold: form!.threshold, unit: form!.unit, wallet_address: form!.wallet === 'all' ? null : form!.wallet, hotkey: form!.hotkey === 'all' || !HOTKEY_METRICS.includes(form!.metric) ? null : form!.hotkey }),
    onSuccess: () => {
      setForm(null);
      refresh();
    },
  });
  const toggle = useMutation({ mutationFn: (r: Rule) => send('PATCH', `/api/alerts/${r.id}`, { enabled: !r.enabled }), onSuccess: refresh });
  const del = useMutation({ mutationFn: (r: Rule) => send('DELETE', `/api/alerts/${r.id}`), onSuccess: refresh });
  const notify = useQuery({ queryKey: ['notify'], queryFn: () => getJson<NotifySettings>('/api/notify') });
  const [tested, setTested] = useState<{ id: string; ok: boolean; text: string } | null>(null);
  const test = useMutation({
    mutationFn: (r: Rule) => postJson<void>(`/api/alerts/${r.id}/test`),
    onMutate: () => setTested(null),
    onSuccess: (_, r) => setTested({ id: r.id, ok: true, text: 'test sent to Telegram' }),
    onError: (e, r) => setTested({ id: r.id, ok: false, text: e.message }),
  });
  const connected = notify.data?.t69.configured ?? false;

  const days = hist.data?.days ?? [];
  const label = (a: string | null) => (a ? (wallets.data?.find((w) => w.address === a)?.label ?? short(a)) : 'all wallets');
  const validators = hist.data?.validators ?? [];
  const vLabel = (h: string, l?: string | null) => h === ANY ? 'any validator' : l ?? validators.find((v) => v.hotkey === h)?.label ?? short(h);
  // The preview replays portfolio-wide daily points, so it does not apply to a single validator.
  const supported = (m: Rule['metric'], hotkey?: string | null) => (m === 'claimable_real_delta' || m === 'claimable_level') && !hotkey;
  const history = (rules.data ?? [])
    .filter((r) => r.enabled && supported(r.metric, r.hotkey))
    .flatMap((r) => fires(r, days).map((f) => ({ ...f, rule: `${metricText(r.metric)} ${r.op} ${r.threshold}${unitText(r.unit)}` })))
    .sort((a, b) => (a.day < b.day ? 1 : -1))
    .slice(0, 40);

  const submit = (e: FormEvent) => {
    e.preventDefault();
    create.mutate();
  };

  return (
    <>
      <Page
        title="Alerts"
        actions={<button type="button" className="btn-primary" onClick={() => setForm({ metric: 'claimable_level', op: 'above', threshold: '1', unit: 'tao', wallet: 'all', hotkey: ANY })}>+ new rule</button>}
      >
        <p role="note" className="notice notice-info m0">
          Rules are checked every 5 minutes. A rule sends one Telegram message when its condition is met and is marked as sent. It alerts again only after the value drops back (for claimable: after you claim) and crosses the threshold again. With “any validator”, each validator is tracked on its own.
        </p>

        <Panel id="telegram" title="Telegram (t69)">
          <TelegramSettings />
        </Panel>

        {form && (
          <Panel title="New rule">
            <form onSubmit={submit} className="stack">
              <div className="row wrap-end">
                <label className="field"><span>When</span>
                  <select value={form.metric} onChange={(e) => { const m = e.target.value as Rule['metric']; setForm({ ...form, metric: m, unit: METRICS.find((x) => x[0] === m)![2][0]!, hotkey: form.hotkey === ANY && m !== 'claimable_level' ? 'all' : form.hotkey }); }}>
                    {METRICS.map(([m, t]) => <option key={m} value={m}>{t}</option>)}
                  </select>
                </label>
                <label className="field"><span>is</span>
                  <select value={form.op} onChange={(e) => setForm({ ...form, op: e.target.value as Rule['op'] })}><option value="below">below</option><option value="above">above</option></select>
                </label>
                <label className="field"><span>value</span>
                  <input value={form.threshold} onChange={(e) => setForm({ ...form, threshold: e.target.value })} inputMode="decimal" className="w-num" />
                </label>
                <label className="field"><span>unit</span>
                  <select value={form.unit} onChange={(e) => setForm({ ...form, unit: e.target.value as Rule['unit'] })}>
                    {METRICS.find((x) => x[0] === form.metric)![2].map((u) => <option key={u} value={u}>{unitText(u)}</option>)}
                  </select>
                </label>
                <label className="field"><span>for wallet</span>
                  <select value={form.wallet} onChange={(e) => setForm({ ...form, wallet: e.target.value })}>
                    <option value="all">all wallets</option>
                    {(wallets.data ?? []).map((w) => <option key={w.address} value={w.address}>{w.label}</option>)}
                  </select>
                </label>
                {HOTKEY_METRICS.includes(form.metric) && (
                  <label className="field"><span>validator</span>
                    <select value={form.hotkey} onChange={(e) => setForm({ ...form, hotkey: e.target.value })}>
                      {form.metric === 'claimable_level' && <option value={ANY}>any validator (each one separately)</option>}
                      <option value="all">all validators (sum)</option>
                      {validators.map((v) => <option key={v.hotkey} value={v.hotkey}>{vLabel(v.hotkey, v.label)}</option>)}
                    </select>
                  </label>
                )}
              </div>
              <p className="dim m0">
                {supported(form.metric, HOTKEY_METRICS.includes(form.metric) && form.hotkey !== 'all' ? form.hotkey : null) && !Number.isNaN(Number(form.threshold))
                  ? <>Preview: would have fired <span className="strong">{fires({ ...form, threshold: form.threshold }, days).length}</span> times since {days[0]?.day ?? '—'}.</>
                  : 'Preview is available for claimable rules over all validators.'}
              </p>
              {create.isError && <ErrorBox error={create.error} />}
              <div className="row">
                <button type="submit" className="btn-primary" disabled={create.isPending || Number.isNaN(Number(form.threshold))}>Save rule</button>
                <button type="button" className="btn" onClick={() => setForm(null)}>Cancel</button>
              </div>
            </form>
          </Panel>
        )}

        <Panel title="Rules">
          {rules.isPending ? <Loading /> : rules.isError ? <ErrorBox error={rules.error} /> : rules.data.length === 0 ? <p className="dim m0">No rules yet. Try “claimable level above 1 τ · any validator”.</p> : (
            <ul className="rules">
              {rules.data.map((r) => (
                <li key={r.id}>
                  <button type="button" role="switch" aria-checked={r.enabled} className={`switch${r.enabled ? ' on' : ''}`} onClick={() => toggle.mutate(r)} aria-label={`${r.enabled ? 'Disable' : 'Enable'} rule`}>
                    {r.enabled ? 'ON' : 'OFF'}
                  </button>
                  <span className="grow">
                    <span className={r.enabled ? 'strong' : 'dim'}>{metricText(r.metric)} {r.op} {r.threshold}{unitText(r.unit)}</span>
                    <br />
                    <span className="dim small">
                      {label(r.wallet_address)}{r.hotkey === ANY ? ' · any validator' : r.hotkey ? ` · validator ${vLabel(r.hotkey, r.hotkey_label)}` : ''} · {r.channels.join(', ')}
                      {r.enabled && r.active ? ' · condition met now' : ''}
                      {r.last_fired ? ` · sent ${ago(r.last_fired)}` : ''}
                      {r.waiting > 0 ? (r.hotkey === ANY ? ` · ${r.waiting} waiting for claim` : ' · waiting for claim') : ''}
                      {supported(r.metric, r.hotkey) ? ` · ${fires(r, days).length} fires in history` : ''}
                    </span>
                    {tested?.id === r.id && <><br /><span role={tested.ok ? 'status' : 'alert'} className={`small ${tested.ok ? 'up' : 'down'}`}>{tested.text}</span></>}
                  </span>
                  <button type="button" className="btn" disabled={!connected || (test.isPending && test.variables?.id === r.id)} title={connected ? 'Send this rule to Telegram now, with its current value' : 'Save a t69 API key first'} onClick={() => test.mutate(r)}>
                    {test.isPending && test.variables?.id === r.id ? 'sending…' : 'test'}
                  </button>
                  <button type="button" className="btn btn-danger" onClick={() => del.mutate(r)}>delete</button>
                </li>
              ))}
            </ul>
          )}
        </Panel>

        <Panel title="History" right={<span className="dim small">enabled claimable rules, evaluated on real daily points</span>}>
          {history.length === 0 ? <p className="dim m0">Nothing would have fired.</p> : (
            <div className="scroll-x">
              <table className="tbl">
                <thead><tr><th>DAY</th><th>RULE</th><th className="r">VALUE</th></tr></thead>
                <tbody>{history.map((h, i) => <tr key={i}><td className="dim">{h.day}</td><td>{h.rule}</td><td className="r">{h.value}</td></tr>)}</tbody>
              </table>
            </div>
          )}
        </Panel>
      </Page>
      <KeyBar keys={[{ k: 'esc', label: 'back', to: '/' }, { k: '?', label: 'help', to: '/help' }]} />
    </>
  );
}
