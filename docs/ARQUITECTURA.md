# Arquitectura de Claude Duo

## De dónde parte: hcom

[hcom](HCOM.md) conecta agentes de programación entre terminales. Su circuito es `agente → hooks → SQLite → hooks → otro agente`. Este es el resultado de analizarlo:

| Pieza de hcom | Qué aporta | Uso en Claude Duo |
|---|---|---|
| Hooks de Claude y entrega de mensajes | Mensajes en mitad de un turno y despertar de sesiones inactivas | Tal cual |
| Lanzador y PTY (Unix y ConPTY) | Sesiones interactivas en segundo plano o en ventanas | Tal cual |
| `hcom r`, `kill`, detección de procesos muertos | Reanudar conversaciones y limpiar | Tal cual, desde el supervisor |
| Hooks por ejecución (`--settings`) | No modifica la configuración del usuario | Tal cual; con rutas absolutas al motor propio |
| Lectura de transcripciones | Consumo de tokens | Para los límites y `status` |
| Capa `sys/` | Procesos, señales y bloqueos en Windows y Unix | Tal cual |
| Pruebas con Claude real y modelo simulado | Integración verificable sin gastar tokens | Ampliadas a dos cuentas |

Lo que hcom no tiene, y es lo que añade este proyecto: dos cuentas, consenso, tablero, worktrees, reservas, revisión obligatoria, integración y supervisión.

## Piezas

Todo lo nuevo está en `src/duo/`. hcom se toca en unas pocas líneas que llaman a ese módulo, para poder incorporar sus versiones futuras sin dolor.

| Archivo | Responsabilidad |
|---|---|
| `store.rs` | Tablero, planes, notas y registro en SQLite |
| `engine.rs` | El protocolo: qué le toca a cada uno y qué está permitido |
| `git.rs`, `checks.rs`, `ops.rs` | Ramas, worktrees, comprobaciones, entrega y fusión |
| `guard.rs` | Rechazo de ediciones fuera de turno, desde el hook PreToolUse |
| `session.rs`, `supervisor.rs` | Arrancar, despertar, recuperar y limitar a los agentes |
| `accounts.rs` | Un `CLAUDE_CONFIG_DIR` por cuenta |
| `prompts.rs` | Todo lo que leen los agentes |
| `cli.rs`, `view.rs` | El comando y lo que ve el usuario |

`claude-duo` es un ejecutable mínimo que busca el `hcom` instalado a su lado y ejecuta `hcom duo …`. Nunca usa otro hcom que haya en el `PATH`.

```text
~/.claude-duo/                  (CLAUDE_DUO_HOME)
  accounts/{a,b}/               CLAUDE_CONFIG_DIR de cada cuenta
  projects/<repo>-<hash>/
    duo.db                      tablero, planes, notas y registro
    hcom/                       mensajes y sesiones, aislados de cualquier otro hcom
    wt/{a,b}                    donde trabaja cada agente
    wt/{a,b}-review             donde lee el trabajo del otro
    wt/main                     integración: solo entra lo aprobado
    logs/                       salida completa de las comprobaciones
```

## Decisiones

**Las reglas están en el código, no en las instrucciones.** Un modelo puede olvidar o reinterpretar un prompt. Por eso cada agente repite un único ciclo: ejecuta `claude-duo next`, hace lo que dice y vuelve a empezar. El motor calcula el siguiente paso a partir del tablero y rechaza lo que no toca. También ahorra tokens: cada agente recibe solo lo que necesita en ese momento.

**Sin jefe.** Quién propone primero se decide por sorteo, con la ejecución como semilla. Los análisis son ciegos: ninguno se ve hasta que están los dos, para que el segundo no se limite a dar la razón al primero.

**Todo termina.** Cada bucle posible tiene un límite y una salida definida:

| Bucle | Límite | Salida |
|---|---|---|
| Debate | 4 planes | Se adopta el último y el desacuerdo queda registrado |
| Revisión de una tarea | 3 rondas | La tarea pasa al revisor; si vuelve a agotarse, se bloquea |
| Verificación final | 3 rondas | Se cierra con lo pendiente anotado |
| Mensajes directos | 6 por agente hasta que avance el tablero; sin repetidos | Se rechazan |
| Renuncias | Una por agente | Tarea bloqueada, y las que dependen de ella |
| Tamaño y tiempo | 40 tareas, 8 horas; tokens opcional | Pausa |

Esperar no cuesta nada: un agente sin trabajo termina su turno y lo despierta el movimiento del otro. No hay sondeo.

**Reparto dinámico.** No se asignan tareas de antemano. Al quedar libre, cada agente toma la mejor disponible: primero revisar lo del otro (lo desbloquea), luego terminar lo suyo, y por último una tarea nueva. La puntuación combina camino crítico, dificultad ya asumida por cada uno y la preferencia acordada. Con dos tareas propias pendientes de revisión no se toman más.

**Tres barreras contra los conflictos.** Los planes con tareas paralelas que comparten archivos se rechazan. El hook impide editar lo reservado por el otro. Y al entregar se compara el diff real, así que tampoco cuela lo hecho desde el terminal.

**Integración comprobada.** Al entregar, la rama incorpora lo último integrado y pasa las comprobaciones. Al aprobar, se fusiona en un worktree aparte; si el contenido no es idéntico al ya probado, se vuelve a probar. Solo entonces avanza la rama de integración. La base de datos manda: si algo se interrumpe a medias, la rama se devuelve al último commit registrado. Solo se puede aprobar la versión exacta que se ha revisado.

**El contexto no depende de la conversación.** Objetivo, plan, decisiones, notas y tablero se inyectan al iniciar, reanudar o compactar una sesión. Si no se puede reanudar una conversación, una nueva continúa desde ahí.

**El supervisor es prescindible.** Es un bucle sin modelo que revive sesiones, recuerda tareas olvidadas y aplica los límites. Si se cierra, los agentes siguen avanzando entre ellos. Tras 15 minutos sin poder contar con un agente, su tarea vuelve al tablero con el trabajo sin confirmar guardado en un commit.

## Límites conocidos

- La guarda de edición lee herramientas de edición y algunos comandos de git; no analiza cualquier comando de shell. Impide accidentes, no a un agente malintencionado: ambos se ejecutan con tu usuario.
- El límite de tokens se mide cada minuto sobre la sesión principal de cada agente; puede rebasarse un poco y no cuenta subagentes.
- Una ejecución a la vez por repositorio.
- Los mensajes del programa están en inglés; los agentes escriben en el idioma del objetivo.

## Fases de desarrollo

1. Análisis de hcom y diseño.
2. Tablero y protocolo, con simulación de agentes que toman decisiones al azar.
3. Worktrees, comprobaciones, integración y guarda.
4. Cuentas, sesiones, supervisor y comando.
5. Pruebas de extremo a extremo con Claude Code real.
6. Empaquetado y documentación.

Pendiente: prueba con dos cuentas reales, publicación de la versión y página web. Para la web, `claude-duo status --json` y `report` ya ofrecen los datos que haría falta mostrar.

## Qué está probado

| Prueba | Alcance |
|---|---|
| `src/duo/engine_tests.rs` | Reglas del protocolo y 150 simulaciones de agentes aleatorios: siempre terminan |
| `src/duo/ops_tests.rs` | Entrega, revisión, conflictos, reservas y abandono sobre repositorios git reales |
| `tests/claude_duo.rs` | Dos procesos reales de Claude Code con credenciales distintas contra un modelo simulado: ciclo completo, caída de un agente a mitad de tarea, pausa y reanudación |

| Plataforma | Estado |
|---|---|
| Linux | Todo lo anterior, en local y en la CI |
| Windows | Todo lo anterior, en la CI (`windows-latest`); no se ha probado en un equipo de escritorio |
| WSL2 | Usa la versión de Linux; no se ha probado en una máquina real |
| macOS | Sin probar: GitHub no ha llegado a asignar una máquina. La CI no incluye ahí la prueba de extremo a extremo |

El modelo simulado demuestra que el mecanismo funciona, no la calidad de lo que dos modelos reales acuerden. Eso hay que evaluarlo con cuentas de verdad.

```bash
cargo test
```

```bash
cargo test --test claude_duo -- --ignored
```

La segunda necesita la versión de Claude Code fijada en `scripts/mock-tools.pins`.
