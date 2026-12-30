---
trigger: always_on
---

# Regras de Git e GitHub (NemesisBr1307/Izanagi)

Antes de editar arquivos ou executar qualquer comando de sincronização com o GitHub:

1. **Verificação do recurso gravável:** confirme se o repositório `NemesisBr1307/Izanagi` está anexado como recurso gravável nesta sessão.
2. **Credenciais do Git:** remova eventuais overrides de `credential.helper` em `~/.gitconfig`, preservando apenas o helper padrão do sistema. **Nunca** execute `gh auth setup-git`.
3. **Sincronização obrigatória:** sempre rode `git pull --rebase origin main` antes de qualquer `git push`.
4. **Arquivos proibidos no Git:** nunca versione `Cargo.lock` (nem `bun.lock` / `bun.lockb`).
5. **Fallback imediato em HTTP 403:** se o `git push` falhar com erro 403, **não** entre em loop tentando novamente nem altere credenciais; gere um arquivo `.patch` bruto com `git format-patch -1 HEAD` e informe o caminho do patch gerado.
6. **Validação exclusivamente via CI:** não inclua blocos de comandos manuais em PowerShell ou Bash para validação local na resposta final; todo build e teste é executado pelo workflow .github/workflows/ci.yml.

