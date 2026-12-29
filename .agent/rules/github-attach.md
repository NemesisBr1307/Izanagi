---
trigger: always_on
---

# Publicação do Izanagi no Antigravity

- Confirme que `NemesisBr1307/Izanagi` está anexado como recurso gravável e que `origin` aponta para esse repositório.
- Consulte `git config --show-origin --get-all credential.helper`. No ambiente do Antigravity, remova os overrides de `credential.helper` de `~/.gitconfig` com `git config --global --unset-all credential.helper` se presentes. Confirme que apenas o helper de `/etc/gitconfig` permanece. Nunca execute `gh auth setup-git`.
- Nunca inclua `Cargo.lock` no commit. Confira `git diff --cached --name-only`.
- Antes do push, execute `git pull --rebase origin main`. Resolva conflitos e valide o resultado antes de publicar.
- Se receber HTTP 403, interrompa as tentativas. Execute `git format-patch -1 HEAD` e entregue o arquivo `.patch` bruto gerado pelo Git.
