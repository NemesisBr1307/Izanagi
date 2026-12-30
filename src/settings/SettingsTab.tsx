import { useEffect, useState } from "react";
import { RefreshCw } from "lucide-react";
import { getConfig, isTauriRuntime } from "../bridge/tauri";
import type { ConfigStateDto } from "../bridge/types";
import { formatBytesPtBr } from "../timeline/math";

export function SettingsTab() {
  const [data, setData] = useState<ConfigStateDto | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);

  const load = async () => {
    if (!isTauriRuntime()) return;
    setLoading(true);
    setError(null);
    try {
      const cfg = await getConfig();
      setData(cfg);
    } catch (err) {
      setError(String(err));
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    void load();
  }, []);

  const cfg = data?.config;

  return (
    <section className="flex flex-1 flex-col gap-4 overflow-auto p-5">
      <div className="flex flex-wrap items-center justify-between gap-3 border-b border-border-subtle pb-3">
        <div>
          <h1 className="text-base font-semibold text-text-primary">Configurações</h1>
          <p className="mt-0.5 text-xs text-text-secondary">
            Resumo somente leitura da configuração ativa do núcleo (editor completo e teste de
            microfone/VU entram no Lote 4).
          </p>
        </div>
        <button
          type="button"
          onClick={() => void load()}
          disabled={loading || !isTauriRuntime()}
          className="flex items-center gap-1.5 rounded-md border border-border-subtle bg-bg-elevated px-3 py-1.5 text-xs font-medium text-text-primary hover:border-accent/60 disabled:opacity-45"
        >
          <RefreshCw className="h-3.5 w-3.5" aria-hidden="true" />
          <span>{loading ? "Carregando..." : "Recarregar"}</span>
        </button>
      </div>

      {error && (
        <div className="rounded-md border border-recording/50 bg-recording/10 px-3 py-2 text-xs text-red-200">
          {error}
        </div>
      )}

      <div className="grid gap-4 md:grid-cols-2">
        <div className="rounded-md border border-border-subtle bg-bg-surface p-4">
          <h2 className="text-xs font-semibold uppercase tracking-wider text-text-secondary">
            Pastas e retenção
          </h2>
          <dl className="mt-3 space-y-2 text-xs">
            <div className="flex justify-between gap-4">
              <dt className="text-text-secondary">Buffer</dt>
              <dd className="truncate font-mono text-text-primary">{cfg?.buffer_root ?? "—"}</dd>
            </div>
            <div className="flex justify-between gap-4">
              <dt className="text-text-secondary">Exportações</dt>
              <dd className="truncate font-mono text-text-primary">{cfg?.export_root ?? "—"}</dd>
            </div>
            <div className="flex justify-between gap-4">
              <dt className="text-text-secondary">Retenção</dt>
              <dd className="font-mono tabular-nums text-text-primary">
                {cfg?.retention_secs ? `${Math.round(cfg.retention_secs / 60)} min` : "—"}
              </dd>
            </div>
            <div className="flex justify-between gap-4">
              <dt className="text-text-secondary">Uso gerenciado</dt>
              <dd className="font-mono tabular-nums text-text-primary">
                {data ? formatBytesPtBr(Number(data.managedBytes)) : "—"}
              </dd>
            </div>
            <div className="flex justify-between gap-4">
              <dt className="text-text-secondary">Livre no volume</dt>
              <dd className="font-mono tabular-nums text-text-primary">
                {data ? formatBytesPtBr(Number(data.freeVolumeBytes)) : "—"}
              </dd>
            </div>
          </dl>
        </div>

        <div className="rounded-md border border-border-subtle bg-bg-surface p-4">
          <h2 className="text-xs font-semibold uppercase tracking-wider text-text-secondary">
            Vídeo, áudio e atalhos
          </h2>
          <dl className="mt-3 space-y-2 text-xs">
            <div className="flex justify-between gap-4">
              <dt className="text-text-secondary">Resolução / FPS</dt>
              <dd className="font-mono tabular-nums text-text-primary">
                {cfg?.max_width && cfg?.max_height && cfg?.fps
                  ? `${cfg.max_width}×${cfg.max_height} @ ${cfg.fps} fps`
                  : "—"}
              </dd>
            </div>
            <div className="flex justify-between gap-4">
              <dt className="text-text-secondary">Bitrate de vídeo</dt>
              <dd className="font-mono tabular-nums text-text-primary">
                {cfg?.video_bitrate_bps
                  ? `${(cfg.video_bitrate_bps / 1_000_000).toFixed(1)} Mbit/s`
                  : "—"}
              </dd>
            </div>
            <div className="flex justify-between gap-4">
              <dt className="text-text-secondary">Microfone na gravação</dt>
              <dd className="text-text-primary">
                {cfg?.audio?.microphone_enabled ? "Habilitado" : "Desabilitado"}
              </dd>
            </div>
            <div className="flex justify-between gap-4">
              <dt className="text-text-secondary">Pausar ao minimizar</dt>
              <dd className="text-text-primary">
                {cfg?.pause_when_minimized ? "Sim" : "Não"}
              </dd>
            </div>
            <div className="flex justify-between gap-4">
              <dt className="text-text-secondary">Atalhos globais</dt>
              <dd className="font-mono text-text-primary">
                {data?.shortcuts?.length
                  ? data.shortcuts.map((s) => s.display).join(" · ")
                  : "Ctrl+Alt+F9 / F10 / F11"}
              </dd>
            </div>
          </dl>
        </div>
      </div>
    </section>
  );
}
