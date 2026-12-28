# Claude Duo

**Dos cuentas de Claude Code, un mismo objetivo.** Das una sola instrucción; dos agentes con la misma autoridad analizan por separado, debaten, acuerdan un plan, se reparten el trabajo, se revisan el código mutuamente y solo terminan cuando ambos firman el resultado.

```bash
claude-duo start "Añade exportación a CSV a los informes, con tests"
```

Claude Duo es un fork de [hcom](https://github.com/aannoo/hcom), de aannoo, que aporta la mensajería y el control de sesiones. No es un producto de Anthropic ni está afiliado a ella.

> **Estado: 0.1, sin publicar todavía.** Probado de extremo a extremo en Linux y Windows con dos procesos reales de Claude Code contra un modelo simulado. Aún falta probarlo con dos cuentas reales, y en macOS y WSL2. Detalle en [Qué está probado](docs/ARQUITECTURA.md#qué-está-probado).

## Instalación

Necesitas [Claude Code](https://code.claude.com/docs/en/setup), git y dos cuentas de Claude con acceso a Claude Code.

Hasta que haya una versión publicada, se compila desde el código (Rust 1.89 o posterior). En Linux, macOS y WSL2:

```bash
git clone https://github.com/leofdezzz/claude-duo && cd claude-duo
```

```bash
cargo install --locked --path . --root ~/.claude-duo
```

Añade `~/.claude-duo/bin` a tu `PATH`. En Windows (PowerShell), lo mismo con:

```powershell
cargo install --locked --path . --root "$env:USERPROFILE\.claude-duo"
```

Se instalan dos ejecutables que deben seguir juntos: `claude-duo` y su motor, `hcom`. Si ya usas hcom por tu cuenta, no pongas esa carpeta en el `PATH`: enlaza solo `claude-duo` (`ln -s ~/.claude-duo/bin/claude-duo ~/.local/bin/`).

**Windows:** instala [Git para Windows](https://git-scm.com/download/win); Claude Code usa su Bash.
**WSL2:** instala todo dentro de WSL, Claude Code incluido, y ten el repositorio en tu carpeta de Linux (`~/…`), no en `/mnt/c`, donde git va mucho más lento.

## Conectar las dos cuentas

Solo la primera vez:

```bash
claude-duo login a
```

```bash
claude-duo login b
```

Cada una abre el inicio de sesión normal de Claude Code. Si el navegador ya tiene abierta la primera cuenta, cierra esa sesión o usa una ventana privada para la segunda. Comprueba que todo está listo:

```bash
claude-duo doctor
```

Cada cuenta vive en su propio `CLAUDE_CONFIG_DIR` (`~/.claude-duo/accounts/a` y `b`), así que las dos siguen conectadas a la vez y tu Claude Code de siempre no cambia. Claude Duo no lee ni copia credenciales. ¿Ya tienes una carpeta configurada, o quieres usar tu sesión habitual para una de ellas?

```bash
claude-duo accounts a default
```

```bash
claude-duo accounts b ~/.claude-trabajo
```

Si tienes definidas `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN` o `CLAUDE_CODE_OAUTH_TOKEN`, los agentes no las reciben: harían que ambos usaran la misma cuenta.

> Usa cuentas que tengas derecho a usar y revisa que las condiciones de Anthropic permiten tu caso, sobre todo si son de la misma persona. Cada agente consume el límite de su cuenta.

## Uso

Dentro de tu repositorio:

```bash
claude-duo start "Tu objetivo"
```

Verás el progreso en vivo. `Ctrl-C` deja de mirar, pero los agentes siguen; `claude-duo watch` vuelve. Mejor deja `watch` abierto, o arranca con `--detach`: es lo que recupera a un agente que se cae.

| Comando | Para qué |
|---|---|
| `status` | Fase, agentes, tablero y últimos sucesos (`--json` para otros programas) |
| `watch` | Seguir la ejecución y mantenerla viva |
| `tell -- texto` | Decir algo a los dos agentes; queda anotado para ambos |
| `pause`, `resume` | Parar y continuar, incluso tras reiniciar el ordenador |
| `stop` | Dar la ejecución por terminada |
| `report` | Planes, decisiones, tareas, revisiones y firmas |
| `merge` | Traer el resultado a tu rama actual |
| `clean` | Borrar los worktrees de una ejecución terminada |
| `screen a` | Ver el terminal de un agente; `--type 1 --enter` responde |

El resultado queda en la rama `duo/<ejecución>/main`. **Tu rama y tus archivos no cambian hasta que ejecutas `claude-duo merge`**, y nada se sube a ningún servidor. Los cambios que tengas sin confirmar al empezar no entran en la ejecución.

### Opciones de `start`

| Opción | Por defecto |
|---|---|
| `--check "comando"` (repetible) | Se detectan (Cargo, npm/pnpm/yarn, pytest, Go); si no hay, los acuerdan los agentes |
| `--setup "comando"` | Instala dependencias en cada worktree; se detecta |
| `--permission-mode modo` | `auto` |
| `--model`, `--model-a`, `--model-b` | El de cada cuenta |
| `--terminal nombre` | En segundo plano; con esto se abren en ventanas (`tmux`, `kitty`, `wezterm`…) |
| `--max-hours n` | 8 horas de trabajo |
| `--max-output-tokens n` | Sin límite; suma las dos cuentas, sin contar subagentes |
| `--max-tasks n` | 40 |
| `--init` | Crea el repositorio si no existe |

### Permisos

Nadie mira mientras trabajan, así que importa qué pueden hacer sin preguntar:

- **`auto`** (por defecto): Claude Code revisa cada acción y bloquea las peligrosas. Requiere un modelo y una cuenta que lo admitan; si no, Claude Code vuelve a preguntar y verás «waits for a permission».
- **`dontAsk`**: solo lo que tus ajustes permiten; lo demás se deniega. Añade permisos tras `--`: `claude-duo start "…" --permission-mode dontAsk -- --allowedTools "Edit,Write,Bash(npm:*)"`.
- **`bypassPermissions`**: sin límites. Exige `--accept-risk`; úsalo solo en un contenedor o máquina desechable.

Las comprobaciones (`--check`, `--setup` y las que acuerden los agentes) se ejecutan con tu usuario. Usa Claude Duo en repositorios en los que confíes.

## Cómo colaboran

1. **Análisis independiente.** Cada uno estudia el repositorio sin ver lo que piensa el otro. No se puede editar nada.
2. **Debate.** Por sorteo, uno propone un plan; el otro lo aprueba o contesta con otro plan y objeciones concretas. Máximo cuatro planes; si no hay acuerdo, se adopta el último y el desacuerdo queda por escrito.
3. **Trabajo.** Cada uno toma la siguiente tarea según dependencias, camino crítico, dificultad y carga. Trabaja en su propio worktree y con archivos reservados.
4. **Revisión cruzada.** Se pasan las comprobaciones, el otro lee el código y aprueba o pide cambios. Nadie aprueba lo suyo. Tras tres rondas sin acuerdo, el revisor se queda la tarea.
5. **Firma.** Ambos verifican por separado el resultado integrado. Si falta algo, añaden tareas; si está bien, firman el mismo commit.

Estas reglas las impone el programa, no las instrucciones: un agente no puede saltárselas con `claude-duo`. El porqué de cada decisión está en [docs/ARQUITECTURA.md](docs/ARQUITECTURA.md).

## Si algo se tuerce

| Lo que ves | Qué hacer |
|---|---|
| `agent B waits for a permission` | `claude-duo screen b` y responde con `--type`/`--enter`; o cambia el modo de permisos |
| `hit an API error` | Suele ser el límite de uso. Se reintenta solo; si tarda, su tarea pasa al otro agente |
| `Paused: …` | El motivo va al lado; corrígelo y `claude-duo resume` |
| `agent A dies on every start` | `claude-duo doctor`, y mira `claude-duo screen a` |
| Un agente se cayó o se apagó el equipo | Con `watch` abierto se recupera solo; si no, `claude-duo resume` |

## Más

[Arquitectura](docs/ARQUITECTURA.md) · [Motor hcom](docs/HCOM.md) · [Contribuir](CONTRIBUTING.md) · [Seguridad](SECURITY.md) · Licencia [MIT](LICENSE), con el copyright original de aannoo.
