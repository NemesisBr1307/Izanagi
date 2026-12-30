import { useMemo, useState } from "react";
import {
  AlertTriangle,
  CheckCircle2,
  Clapperboard,
  FolderOpen,
  Loader2,
  RefreshCw,
  Search,
  XCircle,
} from "lucide-react";
import { cancelExport, isTauriRuntime, revealExport } from "../bridge/tauri";
import { parseDecimalMs, type ExportItemDto } from "../bridge/types";
import type { FeedbackNotice } from "../hooks/useIzanagiState";
import { formatBytesPtBr, formatTimelineClock } from "../timeline/math";
import {
  extractFileName,
  filterExportsList,
  formatUtcTimestampPtBr,
  getExportStateMeta,
  resolveExportDisplayFiles,
  translateExportErrorPtBr,
  translateExportModePtBr,
  translateExportStrategyPtBr,
  translateUploadStatePtBr,
  type ExportsFilterKind,
} from "./model";

export interface ExportsTabProps {
  exportsList: ExportItemDto[];
  exportRoot: string;
  onRefresh: () => void;
  onNotify: (tone: FeedbackNotice["tone"], message: string) => void;
  onCancelExport?: (exportId: string) => Promise<unknown>;
  onRevealExport?: (exportId: string, partIndex?: number) => Promise<void>;
}

const FILTER_OPTIONS: Array<{ id: ExportsFilterKind; label: string }> = [
  { id: "all", label: "Todos" },
  { id: "active", label: "Em andamento" },
  { id: "ready", label: "Prontos" },
  { id: "issues", label: "Falhas e cancelados" },
];

export function ExportsTab({
  exportsList,
  exportRoot,
  onRefresh,
  onNotify,
  onCancelExport = cancelExport,
  onRevealExport = revealExport,
}: ExportsTabProps) {
  const [filter, setFilter] = useState<ExportsFilterKind>("all");
  const [search, setSearch] = useState("");
  const [cancellingId, setCancellingId] = useState<string | null>(null);
  const [revealingKey, setRevealingKey] = useState<string | null>(null);
  const runtimeReady = isTauriRuntime();

  const counts = useMemo(() => {
    let active = 0;
    let ready = 0;
    let issues = 0;
    for (const item of exportsList) {
      const meta = getExportStateMeta(item.state);
      if (!meta.isTerminal) active += 1;
      else if (item.state === "local_ready") ready += 1;
      else issues += 1;
    }
    return { total: exportsList.length, active, ready, issues };
  }, [exportsList]);

  const filteredExports = useMemo(
    () => filterExportsList(exportsList, filter, search),
    [exportsList, filter, search]
  );

  const handleCancel = async (exportId: string) => {
    setCancellingId(exportId);
    try {
      await onCancelExport(exportId);
      onNotify("info", `Cancelamento solicitado para a exportação #${exportId}.`);
      onRefresh();
    } catch (err) {
      onNotify("error", `Não foi possível cancelar #${exportId}: ${String(err)}`);
    } finally {
      setCancellingId(null);
    }
  };

  const handleReveal = async (exportId: string, partIndex: number) => {
    const key = `${exportId}:${partIndex}`;
    setRevealingKey(key);
    try {
      await onRevealExport(exportId, partIndex);
    } catch (err) {
      onNotify("error", `Não foi possível abrir no Explorer: ${String(err)}`);
      onRefresh();
    } finally {
      setRevealingKey(null);
    }
  };

  return (
    <section
      aria-label="Histórico e fila de exportações"
      className="flex flex-1 flex-col gap-4 overflow-auto p-5"
    >
      {/* Cabeçalho e resumo */}
      <div className="flex flex-wrap items-end justify-between gap-4 border-b border-border-subtle pb-4">
        <div className="min-w-0">
          <h1 className="text-base font-semibold text-text-primary">Exportações e SaveLast</h1>
          <div className="mt-1 flex flex-wrap items-center gap-x-2 gap-y-1 text-xs text-text-secondary">
            <span>
              Pasta de destino:{" "}
              <span className="font-mono text-text-primary">{exportRoot || "—"}</span>
            </span>
            <span aria-hidden="true">·</span>
            <span className="tabular-nums">{counts.total} no histórico</span>
            {counts.active > 0 && (
              <>
                <span aria-hidden="true">·</span>
                <span className="tabular-nums text-accent">{counts.active} em andamento</span>
              </>
            )}
            <span aria-hidden="true">·</span>
            <span className="tabular-nums text-success">{counts.ready} prontos</span>
          </div>
        </div>

        <button
          type="button"
          onClick={onRefresh}
          className="flex shrink-0 items-center gap-1.5 whitespace-nowrap rounded-md border border-border-subtle bg-bg-elevated px-3 py-1.5 text-xs font-medium text-text-primary hover:border-accent/60"
        >
          <RefreshCw className="h-3.5 w-3.5" aria-hidden="true" />
          <span>Atualizar lista</span>
        </button>
      </div>

      {/* Controles de filtro e busca */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div
          role="tablist"
          aria-label="Filtrar exportações por estado"
          className="flex items-center gap-1 rounded-md border border-border-subtle bg-bg-surface p-1"
        >
          {FILTER_OPTIONS.map((opt) => {
            const active = filter === opt.id;
            return (
              <button
                key={opt.id}
                type="button"
                role="tab"
                aria-selected={active}
                onClick={() => setFilter(opt.id)}
                className={`whitespace-nowrap rounded px-3 py-1 text-xs font-medium transition-colors ${
                  active
                    ? "bg-accent text-white"
                    : "text-text-secondary hover:bg-bg-elevated hover:text-text-primary"
                }`}
              >
                {opt.label}
              </button>
            );
          })}
        </div>

        <label className="relative flex w-full max-w-xs items-center">
          <Search
            className="pointer-events-none absolute left-2.5 h-3.5 w-3.5 text-text-secondary"
            aria-hidden="true"
          />
          <input
            type="search"
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            placeholder="Filtrar por jogo, ID ou arquivo..."
            aria-label="Filtrar exportações"
            className="w-full rounded-md border border-border-subtle bg-bg-surface py-1.5 pl-8 pr-3 text-xs text-text-primary placeholder:text-text-secondary/70 focus:border-accent focus:outline-none"
          />
        </label>
      </div>

      {/* Lista de jobs */}
      {filteredExports.length === 0 ? (
        <div className="flex flex-1 flex-col items-center justify-center rounded-md border border-border-subtle bg-bg-surface p-10 text-center">
          <Clapperboard className="mb-3 h-8 w-8 text-text-secondary/70" aria-hidden="true" />
          <p className="text-sm font-medium text-text-primary">
            {exportsList.length === 0
              ? "Nenhuma exportação registrada ainda"
              : "Nenhuma exportação corresponde ao filtro atual"}
          </p>
          <p className="mt-1 max-w-md text-xs text-text-secondary">
            {exportsList.length === 0
              ? "Selecione um trecho na aba Timeline e Clipes para exportar em um clique, ou use Salvar últimos 30 s na barra superior."
              : "Altere o filtro de estado ou limpe o campo de busca para visualizar todo o histórico."}
          </p>
        </div>
      ) : (
        <div className="divide-y divide-border-subtle overflow-hidden rounded-md border border-border-subtle bg-bg-surface">
          {filteredExports.map((item) => {
            const meta = getExportStateMeta(item.state);
            const effectiveInMs = parseDecimalMs(item.actualInMs ?? item.inMs);
            const effectiveOutMs = parseDecimalMs(item.actualOutMs ?? item.outMs);
            const durationMs = Math.max(0, effectiveOutMs - effectiveInMs);
            const sizeBytes = item.localSizeBytes ? Number(item.localSizeBytes) : null;
            const files = resolveExportDisplayFiles(item);
            const uploadInfo = translateUploadStatePtBr(item.uploadState);
            const errorDetail = translateExportErrorPtBr(item.errorCode);
            const isCancelling = cancellingId === item.exportId;

            return (
              <article
                key={item.exportId}
                data-export-id={item.exportId}
                className="flex flex-col gap-3 px-4 py-3.5 transition-colors hover:bg-bg-elevated/35"
              >
                {/* Linha principal: jogo, intervalo, modo, estratégia, estado e ação de cancelar */}
                <div className="flex flex-wrap items-start justify-between gap-3">
                  <div className="min-w-0 flex-1">
                    <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
                      <span className="font-mono text-xs tabular-nums text-text-secondary">
                        #{item.exportId}
                      </span>
                      <h2 className="truncate text-sm font-semibold text-text-primary">
                        {item.gameName}
                      </h2>
                      <span aria-hidden="true" className="text-text-secondary">
                        ·
                      </span>
                      <span
                        className={`inline-flex items-center gap-1 text-xs font-semibold ${
                          meta.tone === "success"
                            ? "text-success"
                            : meta.tone === "error"
                              ? "text-recording"
                              : meta.tone === "warning"
                                ? "text-amber-300"
                                : meta.tone === "accent"
                                  ? "text-accent-hover"
                                  : "text-text-secondary"
                        }`}
                      >
                        {meta.tone === "success" && (
                          <CheckCircle2 className="h-3.5 w-3.5" aria-hidden="true" />
                        )}
                        {meta.tone === "error" && (
                          <AlertTriangle className="h-3.5 w-3.5" aria-hidden="true" />
                        )}
                        {meta.isIndeterminate && (
                          <Loader2 className="h-3.5 w-3.5 animate-spin" aria-hidden="true" />
                        )}
                        {meta.state === "cancelled" && (
                          <XCircle className="h-3.5 w-3.5" aria-hidden="true" />
                        )}
                        <span>{meta.label}</span>
                      </span>
                    </div>

                    {/* Metadados limpos em linha */}
                    <div className="mt-1 flex flex-wrap items-center gap-x-2 gap-y-0.5 text-xs text-text-secondary">
                      <span className="font-mono tabular-nums text-text-primary">
                        {formatTimelineClock(effectiveInMs, false)} →{" "}
                        {formatTimelineClock(effectiveOutMs, false)} ({(durationMs / 1000).toFixed(1)}{" "}
                        s)
                      </span>
                      <span aria-hidden="true">·</span>
                      <span>{translateExportModePtBr(item.mode)}</span>
                      <span aria-hidden="true">·</span>
                      <span>{translateExportStrategyPtBr(item.strategy, files.length)}</span>
                      {sizeBytes && sizeBytes > 0 ? (
                        <>
                          <span aria-hidden="true">·</span>
                          <span className="font-mono tabular-nums text-text-primary">
                            {formatBytesPtBr(sizeBytes)}
                          </span>
                        </>
                      ) : null}
                      {item.createdUtcMs && (
                        <>
                          <span aria-hidden="true">·</span>
                          <span className="tabular-nums">
                            {formatUtcTimestampPtBr(item.createdUtcMs)}
                          </span>
                        </>
                      )}
                    </div>
                  </div>

                  {/* Ação de cancelamento apenas para trabalhos em andamento */}
                  {meta.isCancellable && (
                    <button
                      type="button"
                      disabled={isCancelling || (!runtimeReady && onCancelExport === cancelExport)}
                      onClick={() => void handleCancel(item.exportId)}
                      className="flex shrink-0 items-center gap-1.5 whitespace-nowrap rounded-md border border-recording/50 bg-recording/10 px-3 py-1.5 text-xs font-medium text-red-200 hover:bg-recording/20 disabled:opacity-45"
                    >
                      <XCircle className="h-3.5 w-3.5" aria-hidden="true" />
                      <span>{isCancelling ? "Cancelando..." : "Cancelar"}</span>
                    </button>
                  )}
                </div>

                {/* Barra de progresso para trabalhos em andamento */}
                {!meta.isTerminal && (
                  <div className="flex flex-col gap-1">
                    <div
                      role="progressbar"
                      aria-label={`Progresso da exportação #${item.exportId}`}
                      aria-valuenow={meta.progressPercent}
                      aria-valuemin={0}
                      aria-valuemax={100}
                      className="h-1.5 w-full overflow-hidden rounded-full bg-bg-elevated"
                    >
                      <div
                        className={`h-full rounded-full transition-all duration-200 ${
                          meta.tone === "warning" ? "bg-amber-400" : "bg-accent"
                        }`}
                        style={{ width: `${meta.progressPercent}%` }}
                      />
                    </div>
                    {item.state === "awaiting_tail" && (
                      <p className="text-[11px] text-amber-200/90">
                        Aguardando o fechamento do fragmento final da cauda aberta antes de iniciar o
                        remux.
                      </p>
                    )}
                  </div>
                )}

                {/* Detalhe explícito de erro */}
                {item.state === "failed" && errorDetail && (
                  <div
                    role="alert"
                    className="flex items-start gap-2 rounded border border-recording/40 bg-recording/10 px-3 py-2 text-xs text-red-200"
                  >
                    <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0" aria-hidden="true" />
                    <span>{errorDetail}</span>
                  </div>
                )}

                {/* Lista de arquivos gerados (parte única ou múltiplas partes _part01, _part02...) */}
                {item.state === "local_ready" && (
                  <div className="flex flex-col gap-1.5 border-t border-border-subtle/60 pt-2.5">
                    {files.length === 0 ? (
                      <p className="text-xs text-amber-200">
                        Arquivo local não encontrado em disco (removido ou movido externamente).
                      </p>
                    ) : (
                      files.map((file, idx) => {
                        const revealKey = `${item.exportId}:${idx}`;
                        const isRevealing = revealingKey === revealKey;
                        const partLabel =
                          files.length > 1 ? `Parte ${idx + 1}/${files.length}` : "Arquivo";
                        return (
                          <div
                            key={`${item.exportId}-part-${idx}-${file.path}`}
                            className="flex flex-wrap items-center justify-between gap-2 text-xs"
                          >
                            <div className="min-w-0 flex-1">
                              <span className="mr-2 font-medium text-text-secondary">
                                {partLabel}:
                              </span>
                              <span
                                title={file.path}
                                className={`font-mono ${
                                  file.exists
                                    ? "text-text-primary"
                                    : "text-text-secondary line-through"
                                }`}
                              >
                                {extractFileName(file.path)}
                              </span>
                              {!file.exists && (
                                <span className="ml-2 text-[11px] font-medium text-amber-300">
                                  Ausente em disco (removido externamente)
                                </span>
                              )}
                            </div>

                            {file.exists ? (
                              <button
                                type="button"
                                disabled={
                                  isRevealing || (!runtimeReady && onRevealExport === revealExport)
                                }
                                onClick={() => void handleReveal(item.exportId, idx)}
                                className="flex shrink-0 items-center gap-1.5 whitespace-nowrap rounded-md border border-border-subtle bg-bg-elevated px-2.5 py-1 text-xs font-medium text-text-primary hover:border-accent/60 disabled:opacity-45"
                              >
                                <FolderOpen className="h-3.5 w-3.5" aria-hidden="true" />
                                <span>
                                  {isRevealing ? "Abrindo..." : "Mostrar no Explorer"}
                                </span>
                              </button>
                            ) : (
                              <span className="shrink-0 text-[11px] text-text-secondary">
                                Indisponível no Explorer
                              </span>
                            )}
                          </div>
                        );
                      })
                    )}
                  </div>
                )}

                {/* Estado remoto discreto (separado do resultado local, sem botões de envio) */}
                <div className="flex flex-wrap items-center justify-between gap-2 text-[11px] text-text-secondary">
                  <span>{uploadInfo.label}</span>
                  {item.localPath && item.state !== "local_ready" && (
                    <span className="truncate font-mono" title={item.localPath}>
                      Destino previsto: {extractFileName(item.localPath)}
                    </span>
                  )}
                </div>
              </article>
            );
          })}
        </div>
      )}
    </section>
  );
}
