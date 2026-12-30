import { Clapperboard, RefreshCw } from "lucide-react";
import {
  parseDecimalMs,
  translateExportStatePtBr,
  type ExportItemDto,
} from "../bridge/types";
import { formatBytesPtBr, formatTimelineClock } from "../timeline/math";

interface ExportsTabProps {
  exportsList: ExportItemDto[];
  exportRoot: string;
  onRefresh: () => void;
}

export function ExportsTab({ exportsList, exportRoot, onRefresh }: ExportsTabProps) {
  return (
    <section className="flex flex-1 flex-col gap-4 overflow-auto p-5">
      <div className="flex flex-wrap items-center justify-between gap-3 border-b border-border-subtle pb-3">
        <div>
          <h1 className="text-base font-semibold text-text-primary">Exportações</h1>
          <p className="mt-0.5 text-xs text-text-secondary">
            Destino configurado:{" "}
            <span className="font-mono text-text-primary">{exportRoot || "—"}</span>
          </p>
        </div>
        <button
          type="button"
          onClick={onRefresh}
          className="flex items-center gap-1.5 rounded-md border border-border-subtle bg-bg-elevated px-3 py-1.5 text-xs font-medium text-text-primary hover:border-accent/60"
        >
          <RefreshCw className="h-3.5 w-3.5" aria-hidden="true" />
          <span>Atualizar lista</span>
        </button>
      </div>

      {exportsList.length === 0 ? (
        <div className="flex flex-1 flex-col items-center justify-center rounded-md border border-border-subtle bg-bg-surface p-8 text-center">
          <Clapperboard className="mb-3 h-8 w-8 text-text-secondary/70" aria-hidden="true" />
          <p className="text-sm font-medium text-text-primary">
            Nenhuma exportação registrada ainda
          </p>
          <p className="mt-1 max-w-md text-xs text-text-secondary">
            Selecione um intervalo na aba Timeline e Clipes e clique em Exportar Clipe, ou use
            Salvar últimos 30 s na barra superior.
          </p>
        </div>
      ) : (
        <div className="overflow-hidden rounded-md border border-border-subtle bg-bg-surface">
          <table className="w-full border-collapse text-left text-xs">
            <thead>
              <tr className="border-b border-border-subtle bg-bg-elevated text-text-secondary">
                <th className="px-3 py-2 font-medium">ID</th>
                <th className="px-3 py-2 font-medium">Jogo</th>
                <th className="px-3 py-2 font-medium">Intervalo</th>
                <th className="px-3 py-2 font-medium">Modo</th>
                <th className="px-3 py-2 font-medium">Estado</th>
                <th className="px-3 py-2 font-medium text-right">Tamanho</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-border-subtle/70">
              {exportsList.map((item) => {
                const inMs = parseDecimalMs(item.actualInMs ?? item.inMs);
                const outMs = parseDecimalMs(item.actualOutMs ?? item.outMs);
                const sizeBytes = item.localSizeBytes ? Number(item.localSizeBytes) : null;
                return (
                  <tr key={item.exportId} className="hover:bg-bg-elevated/40">
                    <td className="px-3 py-2 font-mono tabular-nums text-text-secondary">
                      #{item.exportId}
                    </td>
                    <td className="px-3 py-2 font-medium text-text-primary">{item.gameName}</td>
                    <td className="px-3 py-2 font-mono tabular-nums text-text-secondary">
                      {formatTimelineClock(inMs, false)} → {formatTimelineClock(outMs, false)}
                    </td>
                    <td className="px-3 py-2 text-text-secondary">
                      {item.mode === "editing" ? "Para Edição" : "Mixado"}
                    </td>
                    <td className="px-3 py-2">
                      <span
                        className={
                          item.state === "local_ready"
                            ? "text-success font-medium"
                            : item.state === "failed"
                              ? "text-recording font-medium"
                              : "text-text-primary"
                        }
                      >
                        {translateExportStatePtBr(item.state)}
                      </span>
                      {item.errorCode && (
                        <span className="ml-2 text-[11px] text-red-300">({item.errorCode})</span>
                      )}
                    </td>
                    <td className="px-3 py-2 text-right font-mono tabular-nums text-text-secondary">
                      {sizeBytes && sizeBytes > 0 ? formatBytesPtBr(sizeBytes) : "—"}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}

      <p className="text-[11px] text-text-secondary">
        Ações avançadas de histórico, múltiplos trechos e Mostrar no Explorer serão concluídas no
        Lote 4.
      </p>
    </section>
  );
}
