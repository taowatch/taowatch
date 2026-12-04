import { useState, type FormEvent } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { getJson, postJson } from '../lib/api';
import { ago } from '../lib/format';
import type { NotifySettings } from '../lib/types';
import { ErrorBox, Loading } from './ui';

async function send(method: string, path: string, body?: unknown) {
  const res = await fetch(path, { method, credentials: 'same-origin', headers: body ? { 'Content-Type': 'application/json' } : undefined, body: body ? JSON.stringify(body) : undefined });
  if (!res.ok) throw new Error(((await res.json().catch(() => ({}))) as { error?: string }).error ?? res.statusText);
}

/** Telegram delivery through t69: save the user's API key and send a test message. */
export function TelegramSettings() {
  const qc = useQueryClient();
  const settings = useQuery({ queryKey: ['notify'], queryFn: () => getJson<NotifySettings>('/api/notify') });
  const [editing, setEditing] = useState(false);
  const [key, setKey] = useState('');
  const [msg, setMsg] = useState<{ ok: boolean; text: string } | null>(null);

  const done = (text: string) => setMsg({ ok: true, text });
  const failed = (e: Error) => setMsg({ ok: false, text: e.message });
  const refresh = () => void qc.invalidateQueries({ queryKey: ['notify'] });

  const save = useMutation({
    mutationFn: () => send('PUT', '/api/notify/t69', { api_key: key }),
    onSuccess: () => {
      setKey('');
      setEditing(false);
      done('API key saved. Alerts will be sent to Telegram.');
      refresh();
    },
    onError: failed,
  });
  const test = useMutation({
    mutationFn: (k?: string) => postJson<void>('/api/notify/t69/test', k ? { api_key: k } : {}),
    onSuccess: () => done('Test message sent — check Telegram.'),
    onError: failed,
  });
  const remove = useMutation({
    mutationFn: () => send('DELETE', '/api/notify/t69'),
    onSuccess: () => {
      done('API key removed. Alerts are no longer delivered.');
      refresh();
    },
    onError: failed,
  });

  if (settings.isPending) return <Loading />;
  if (settings.isError) return <ErrorBox error={settings.error} />;
  const t69 = settings.data.t69;

  const submit = (e: FormEvent) => {
    e.preventDefault();
    setMsg(null);
    save.mutate();
  };

  return (
    <div className="stack">
      <p className="dim m0">
        Alerts are sent to Telegram through <a href="https://t69.me" target="_blank" rel="noreferrer">t69</a>. Get an API key there and paste it here.
      </p>
      {t69.configured && !editing ? (
        <div className="row wrap-end">
          <span className="grow">
            <span className="up strong">connected</span>
            <span className="dim"> · key …{t69.key_hint}{t69.updated_at ? ` · saved ${ago(t69.updated_at)}` : ''}</span>
          </span>
          <button type="button" className="btn-primary" disabled={test.isPending} onClick={() => { setMsg(null); test.mutate(undefined); }}>
            {test.isPending ? 'sending…' : 'send test message'}
          </button>
          <button type="button" className="btn" onClick={() => { setMsg(null); setEditing(true); }}>change key</button>
          <button type="button" className="btn btn-danger" disabled={remove.isPending} onClick={() => { setMsg(null); remove.mutate(); }}>remove</button>
        </div>
      ) : (
        <form onSubmit={submit} className="row wrap-end">
          <label className="field grow"><span>t69 API key</span>
            <input type="password" value={key} onChange={(e) => setKey(e.target.value)} autoComplete="off" spellCheck={false} placeholder="paste your API key" />
          </label>
          <button type="button" className="btn" disabled={!key.trim() || test.isPending} onClick={() => { setMsg(null); test.mutate(key.trim()); }}>
            {test.isPending ? 'sending…' : 'test'}
          </button>
          <button type="submit" className="btn-primary" disabled={!key.trim() || save.isPending}>save</button>
          {t69.configured && <button type="button" className="btn" onClick={() => { setKey(''); setEditing(false); }}>cancel</button>}
        </form>
      )}
      {msg && <p role={msg.ok ? 'status' : 'alert'} className={`m0 ${msg.ok ? 'up' : 'down'}`}>{msg.text}</p>}
    </div>
  );
}
