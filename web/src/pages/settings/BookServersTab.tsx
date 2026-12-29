import React, { useEffect, useState } from 'react';
import { ExternalLink, Loader2, RefreshCw } from 'lucide-react';
import { fetchBookServerStatus, fetchBookToolStatus, rescanBookServers, testBookServer, testBookTool } from '../../services/api';
import type { AppConfig, BookLibraryMapping, BookServerStatus, BookToolStatus } from '../../types';

interface Props {
  config: AppConfig;
  setConfig: React.Dispatch<React.SetStateAction<AppConfig | null>>;
}

const inputCls = 'w-full rounded-lg border border-slate-700 bg-slate-800 px-3 py-1.5 text-sm text-slate-200 focus:border-brand-500 focus:outline-none disabled:opacity-60';
const labelCls = 'block text-xs font-semibold text-slate-400 uppercase tracking-wider mb-1';

const emptyAbs = () => ({ enabled: false, url: '', api_token: '', rescan_on_import: false, libraries: [] as BookLibraryMapping[] });
const emptyKavita = () => ({ enabled: false, url: '', api_key: '', rescan_on_import: false, libraries: [] as BookLibraryMapping[] });
const emptyShelfmark = () => ({ enabled: false, url: '', api_key: '', rescan_on_new_books: true });
const emptyLazyLibrarian = () => ({ enabled: false, url: '', api_key: '', rescan_on_new_books: true });

const metricTone = (tone?: string) => {
  if (tone === 'bad') return 'border-rose-500/30 bg-rose-500/10 text-rose-200';
  if (tone === 'warn') return 'border-amber-500/30 bg-amber-500/10 text-amber-200';
  if (tone === 'good') return 'border-emerald-500/30 bg-emerald-500/10 text-emerald-200';
  return 'border-slate-700 bg-slate-800/60 text-slate-300';
};

export const BookServersTab: React.FC<Props> = ({ config, setConfig }) => {
  const abs = config.audiobookshelf ?? emptyAbs();
  const kavita = config.kavita ?? emptyKavita();
  const shelfmark = config.shelfmark ?? emptyShelfmark();
  const lazylibrarian = config.lazylibrarian ?? emptyLazyLibrarian();
  const [statuses, setStatuses] = useState<BookServerStatus[] | null>(null);
  const [toolStatuses, setToolStatuses] = useState<BookToolStatus[] | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [results, setResults] = useState<Record<string, { ok: boolean; text: string }>>({});
  const [rescanning, setRescanning] = useState(false);
  const [rescanResult, setRescanResult] = useState<{ ok: boolean; text: string } | null>(null);

  const refresh = async () => {
    try {
      setStatuses(await fetchBookServerStatus());
    } catch {
      setStatuses([]);
    }
    try {
      setToolStatuses(await fetchBookToolStatus());
    } catch {
      setToolStatuses([]);
    }
  };
  useEffect(() => { refresh(); }, []);

  const setAbs = (patch: Partial<typeof abs>) => setConfig((c) => (c ? { ...c, audiobookshelf: { ...abs, ...patch } } : c));
  const setKavita = (patch: Partial<typeof kavita>) => setConfig((c) => (c ? { ...c, kavita: { ...kavita, ...patch } } : c));
  const setShelfmark = (patch: Partial<typeof shelfmark>) => setConfig((c) => (c ? { ...c, shelfmark: { ...shelfmark, ...patch } } : c));
  const setLazyLibrarian = (patch: Partial<typeof lazylibrarian>) => setConfig((c) => (c ? { ...c, lazylibrarian: { ...lazylibrarian, ...patch } } : c));

  const runTest = async (server: 'audiobookshelf' | 'kavita') => {
    const cfg = server === 'kavita' ? kavita : abs;
    const token = server === 'kavita' ? kavita.api_key : abs.api_token;
    setBusy(server);
    setResults((r) => ({ ...r, [server]: { ok: true, text: 'Testing…' } }));
    try {
      const res = await testBookServer(server, cfg.url, token);
      setResults((r) => ({ ...r, [server]: { ok: res.success, text: res.message } }));
    } catch (e) {
      setResults((r) => ({ ...r, [server]: { ok: false, text: e instanceof Error ? e.message : 'Test failed' } }));
    } finally {
      setBusy(null);
    }
  };

  const runToolTest = async (tool: 'shelfmark' | 'lazylibrarian') => {
    const cfg = tool === 'lazylibrarian' ? lazylibrarian : shelfmark;
    setBusy(tool);
    setResults((r) => ({ ...r, [tool]: { ok: true, text: 'Testing…' } }));
    try {
      const res = await testBookTool(tool, cfg.url, cfg.api_key);
      setResults((r) => ({ ...r, [tool]: { ok: res.success, text: res.message } }));
      if (res.status) {
        setToolStatuses((prev) => {
          const next = (prev ?? []).filter((x) => x.tool !== tool);
          next.push(res.status as BookToolStatus);
          return next;
        });
      }
    } catch (e) {
      setResults((r) => ({ ...r, [tool]: { ok: false, text: e instanceof Error ? e.message : 'Test failed' } }));
    } finally {
      setBusy(null);
    }
  };

  const rescanAll = async () => {
    setRescanning(true);
    setRescanResult(null);
    try {
      const res = await rescanBookServers();
      setRescanResult({ ok: res.ok, text: res.message });
    } catch (e) {
      setRescanResult({ ok: false, text: e instanceof Error ? e.message : 'Rescan failed' });
    } finally {
      setRescanning(false);
    }
  };

  const statusOf = (s: string) => statuses?.find((x) => x.server === s);

  const mappingRows = (server: 'audiobookshelf' | 'kavita') => {
    const cfg = server === 'kavita' ? kavita : abs;
    const update = server === 'kavita' ? setKavita : setAbs;
    const rows = cfg.libraries ?? [];
    const setRows = (libraries: BookLibraryMapping[]) => update({ libraries });
    return (
      <div className="space-y-2">
        <div className="flex items-center justify-between">
          <span className={labelCls}>Library mappings (optional)</span>
          <button
            type="button"
            onClick={() => setRows([...rows, { id: '', name: '', path: '', chaptarr_path: '' }])}
            className="rounded-lg border border-slate-700 px-2 py-1 text-xs text-slate-300 hover:bg-slate-800"
          >
            Add mapping
          </button>
        </div>
        <p className="text-xs text-slate-500">
          Without a mapping, every library is scanned. Add one to scan only the library holding a folder. The Chaptarr path is how Chaptarr sees the folder; the library path is how {server === 'kavita' ? 'Kavita' : 'Audiobookshelf'} sees it.
        </p>
        {rows.map((m, i) => (
          <div key={i} className="grid grid-cols-12 gap-2">
            <input className={`${inputCls} col-span-3`} placeholder="Library ID (optional)" value={m.id} onChange={(e) => setRows(rows.map((r, j) => (j === i ? { ...r, id: e.target.value } : r)))} />
            <input className={`${inputCls} col-span-3`} placeholder="Library name" value={m.name} onChange={(e) => setRows(rows.map((r, j) => (j === i ? { ...r, name: e.target.value } : r)))} />
            <input className={`${inputCls} col-span-3`} placeholder="/books/audio (server path)" value={m.path} onChange={(e) => setRows(rows.map((r, j) => (j === i ? { ...r, path: e.target.value } : r)))} />
            <input className={`${inputCls} col-span-2`} placeholder="/data/audio (Chaptarr)" value={m.chaptarr_path} onChange={(e) => setRows(rows.map((r, j) => (j === i ? { ...r, chaptarr_path: e.target.value } : r)))} />
            <button type="button" onClick={() => setRows(rows.filter((_, j) => j !== i))} className="col-span-1 rounded-lg border border-slate-700 text-xs text-rose-300 hover:bg-rose-500/10">×</button>
          </div>
        ))}
      </div>
    );
  };

  const statusLine = (server: 'audiobookshelf' | 'kavita') => {
    const st = statusOf(server);
    const res = results[server];
    if (res) return <span className={`text-xs ${res.ok ? 'text-emerald-400' : 'text-rose-400'}`}>{res.text}</span>;
    if (!st) return null;
    if (!st.enabled) return <span className="text-xs text-slate-500">Not enabled</span>;
    if (st.error) return <span className="text-xs text-rose-400">{st.error}</span>;
    if (st.online) {
      const libs = st.libraries.map((l) => l.name || l.id).join(', ');
      const count = st.item_count != null ? ` · ${st.item_count} items` : '';
      const expiry = st.key_expiring ? ` · Auth Key expires ${st.key_expires_at ?? 'now'}` : '';
      return <span className={`text-xs ${st.key_expiring ? 'text-amber-300' : 'text-emerald-400'}`}>Online{count}{libs ? ` · ${libs}` : ''}{expiry}</span>;
    }
    return null;
  };

  const toolStatusLine = (tool: 'shelfmark' | 'lazylibrarian') => {
    const res = results[tool];
    if (res) return <span className={`text-xs ${res.ok ? 'text-emerald-400' : 'text-rose-400'}`}>{res.text}</span>;
    const st = toolStatuses?.find((x) => x.tool === tool);
    if (!st) return null;
    if (!st.enabled) return <span className="text-xs text-slate-500">Not enabled</span>;
    if (st.error) return <span className="text-xs text-rose-400">{st.error}</span>;
    if (st.online) return <span className="text-xs text-emerald-400">Online{st.version ? ` · ${st.version}` : ''}</span>;
    return null;
  };

  const toolMetrics = (tool: 'shelfmark' | 'lazylibrarian') => {
    const st = toolStatuses?.find((x) => x.tool === tool);
    if (!st?.online || !st.metrics?.length) return null;
    return (
      <div className="flex flex-wrap gap-1.5">
        {st.metrics.map((m) => (
          <span key={m.key} className={`rounded-md border px-2 py-1 text-[11px] ${metricTone(m.tone)}`}>
            <span className="opacity-70">{m.label}:</span> <span className="font-semibold">{m.value}</span>
          </span>
        ))}
      </div>
    );
  };

  const toolCard = (
    tool: 'shelfmark' | 'lazylibrarian',
    title: string,
    help: React.ReactNode,
    placeholder: string,
  ) => {
    const cfg = tool === 'shelfmark' ? shelfmark : lazylibrarian;
    const update = tool === 'shelfmark' ? setShelfmark : setLazyLibrarian;
    const linkOk = /^https?:\/\//i.test(cfg.url.trim());
    return (
      <div key={tool} className="rounded-xl border border-slate-800 bg-slate-900/50 p-4 space-y-4">
        <div className="flex items-center justify-between">
          <div>
            <h3 className="text-sm font-bold text-slate-200">{title}</h3>
            <p className="text-xs text-slate-500">{help}</p>
          </div>
          <label className="flex items-center space-x-2 text-xs text-slate-300">
            <input type="checkbox" checked={cfg.enabled} onChange={(e) => update({ enabled: e.target.checked })} />
            <span>Enabled</span>
          </label>
        </div>
        <div className="grid grid-cols-2 gap-3">
          <label className="block"><span className={labelCls}>Address</span>
            <input className={inputCls} placeholder={placeholder} value={cfg.url} onChange={(e) => update({ url: e.target.value })} />
          </label>
          <label className="block"><span className={labelCls}>API key</span>
            <input type="password" autoComplete="off" className={inputCls} value={cfg.api_key} onChange={(e) => update({ api_key: e.target.value })} />
          </label>
        </div>
        <label className="flex items-center space-x-2 text-xs text-slate-300">
          <input type="checkbox" checked={cfg.rescan_on_new_books} onChange={(e) => update({ rescan_on_new_books: e.target.checked })} />
          <span>Ask Audiobookshelf/Kavita to scan when {title} adds a new book</span>
        </label>
        <div className="flex flex-wrap items-center gap-3">
          <button type="button" onClick={() => runToolTest(tool)} disabled={busy === tool || !cfg.url}
            className="flex items-center space-x-1.5 rounded-lg border border-slate-700 px-3 py-1.5 text-xs font-semibold text-slate-200 hover:bg-slate-800 disabled:opacity-50">
            {busy === tool && <Loader2 className="h-3.5 w-3.5 animate-spin" />}<span>Test connection</span>
          </button>
          {linkOk && (
            <a href={cfg.url.trim()} target="_blank" rel="noreferrer" className="inline-flex items-center gap-1 text-xs text-brand-400 hover:text-brand-300">
              <ExternalLink className="h-3.5 w-3.5" /><span>Open {title}</span>
            </a>
          )}
          {toolStatusLine(tool)}
        </div>
        {toolMetrics(tool)}
      </div>
    );
  };

  return (
    <div className="space-y-5">
      <div className="flex items-start justify-between gap-4">
        <div>
          <h2 className="text-lg font-bold text-slate-200">Book Servers &amp; Book Tools</h2>
          <p className="text-sm text-slate-400">
            Audiobookshelf and Kavita can be asked to scan after Chaptarr imports, renames or deletes a book, and their library counts shown here.
            Both servers watch their folders themselves, so rescanning is off by default. Shelfmark and LazyLibrarian are read-only
            integrations for status and health; Conduit never routes downloads through them.
          </p>
        </div>
        <div className="flex shrink-0 items-center gap-2">
          <button type="button" onClick={() => void rescanAll()} disabled={rescanning}
            className="flex items-center space-x-1.5 rounded-lg border border-slate-700 px-3 py-1.5 text-xs font-semibold text-slate-300 hover:bg-slate-800 disabled:opacity-50">
            {rescanning ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <RefreshCw className="h-3.5 w-3.5" />}<span>Rescan library servers</span>
          </button>
          <button type="button" onClick={() => void refresh()} className="flex items-center space-x-1.5 rounded-lg border border-slate-700 px-3 py-1.5 text-xs font-semibold text-slate-300 hover:bg-slate-800">
            <RefreshCw className="h-3.5 w-3.5" /><span>Check now</span>
          </button>
        </div>
      </div>

      {rescanResult && (
        <div className={`rounded-xl border p-3 text-xs ${rescanResult.ok ? 'border-emerald-500/30 bg-emerald-500/10 text-emerald-300' : 'border-amber-500/30 bg-amber-500/10 text-amber-200'}`}>
          {rescanResult.text}
        </div>
      )}

      <div className="rounded-xl border border-slate-800 bg-slate-900/50 p-4 space-y-4">
        <div className="flex items-center justify-between">
          <div>
            <h3 className="text-sm font-bold text-slate-200">Audiobookshelf</h3>
            <p className="text-xs text-slate-500">An admin user's API token (Settings → Users → your account).</p>
          </div>
          <label className="flex items-center space-x-2 text-xs text-slate-300">
            <input type="checkbox" checked={abs.enabled} onChange={(e) => setAbs({ enabled: e.target.checked })} />
            <span>Enabled</span>
          </label>
        </div>
        <div className="grid grid-cols-2 gap-3">
          <label className="block"><span className={labelCls}>Address</span>
            <input className={inputCls} placeholder="http://audiobookshelf:13378" value={abs.url} onChange={(e) => setAbs({ url: e.target.value })} />
          </label>
          <label className="block"><span className={labelCls}>API token</span>
            <input type="password" autoComplete="off" className={inputCls} value={abs.api_token} onChange={(e) => setAbs({ api_token: e.target.value })} />
          </label>
        </div>
        <label className="flex items-center space-x-2 text-xs text-slate-300">
          <input type="checkbox" checked={abs.rescan_on_import} onChange={(e) => setAbs({ rescan_on_import: e.target.checked })} />
          <span>Ask Audiobookshelf to scan after Chaptarr imports, renames or deletes a book</span>
        </label>
        {mappingRows('audiobookshelf')}
        <div className="flex items-center space-x-3">
          <button type="button" onClick={() => runTest('audiobookshelf')} disabled={busy === 'audiobookshelf' || !abs.url || !abs.api_token}
            className="flex items-center space-x-1.5 rounded-lg border border-slate-700 px-3 py-1.5 text-xs font-semibold text-slate-200 hover:bg-slate-800 disabled:opacity-50">
            {busy === 'audiobookshelf' && <Loader2 className="h-3.5 w-3.5 animate-spin" />}<span>Test connection</span>
          </button>
          {statusLine('audiobookshelf')}
        </div>
      </div>

      <div className="rounded-xl border border-slate-800 bg-slate-900/50 p-4 space-y-4">
        <div className="flex items-center justify-between">
          <div>
            <h3 className="text-sm font-bold text-slate-200">Kavita</h3>
            <p className="text-xs text-slate-500">An admin user's Auth Key (User Settings → Manage Auth Keys). Scans need an admin key.</p>
          </div>
          <label className="flex items-center space-x-2 text-xs text-slate-300">
            <input type="checkbox" checked={kavita.enabled} onChange={(e) => setKavita({ enabled: e.target.checked })} />
            <span>Enabled</span>
          </label>
        </div>
        <div className="grid grid-cols-2 gap-3">
          <label className="block"><span className={labelCls}>Address</span>
            <input className={inputCls} placeholder="http://kavita:5000" value={kavita.url} onChange={(e) => setKavita({ url: e.target.value })} />
          </label>
          <label className="block"><span className={labelCls}>Auth Key</span>
            <input type="password" autoComplete="off" className={inputCls} value={kavita.api_key} onChange={(e) => setKavita({ api_key: e.target.value })} />
          </label>
        </div>
        <label className="flex items-center space-x-2 text-xs text-slate-300">
          <input type="checkbox" checked={kavita.rescan_on_import} onChange={(e) => setKavita({ rescan_on_import: e.target.checked })} />
          <span>Ask Kavita to scan after Chaptarr imports, renames or deletes a book</span>
        </label>
        {mappingRows('kavita')}
        <div className="flex items-center space-x-3">
          <button type="button" onClick={() => runTest('kavita')} disabled={busy === 'kavita' || !kavita.url || !kavita.api_key}
            className="flex items-center space-x-1.5 rounded-lg border border-slate-700 px-3 py-1.5 text-xs font-semibold text-slate-200 hover:bg-slate-800 disabled:opacity-50">
            {busy === 'kavita' && <Loader2 className="h-3.5 w-3.5 animate-spin" />}<span>Test connection</span>
          </button>
          {statusLine('kavita')}
        </div>
      </div>

      <div className="space-y-4 pt-2">
        <div>
          <h3 className="text-base font-bold text-slate-200">Book Tools</h3>
          <p className="text-sm text-slate-400">
            Read-only status and health for book search/acquisition tools. When a tool's library grows and its option below is on,
            Conduit asks the enabled library servers above to scan. Use <strong>Rescan library servers</strong> to scan them on demand.
          </p>
        </div>
        {toolCard(
          'shelfmark',
          'Shelfmark',
          <>API key from Shelfmark's <code>SHELFMARK_API_KEY</code> (or <code>SHELFMARK_API_KEY_READONLY</code> on newer builds). Leave empty only when Shelfmark has no authentication.</>,
          'http://shelfmark:8084',
        )}
        {toolCard(
          'lazylibrarian',
          'LazyLibrarian',
          <>Enable the API and copy its key in LazyLibrarian's Config → Server and Access. The read-only API key is enough.</>,
          'http://lazylibrarian:5299',
        )}
      </div>
    </div>
  );
};

export default BookServersTab;
