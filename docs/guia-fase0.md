# Guía Fase 0 — Ver y controlar un PC Windows desde el Mac

Escenario: el **Mac** ejecuta el servidor de señalización y el **viewer**; el
**PC Windows** (misma red local) ejecuta el **agente**. El vídeo y el input viajan
P2P cifrados (DTLS-SRTP); el servidor solo intercambia el SDP.

```
 Mac (192.168.1.9)                         PC Windows
 ┌──────────────────────┐   WebSocket   ┌──────────────────┐
 │ signaling :8080      │◄──────────────│ vv-agent.exe     │
 │ vv-viewer  ◄─────────┼── WebRTC P2P ─┼─► captura+input  │
 └──────────────────────┘  (UDP, DTLS)  └──────────────────┘
```

## 0. Requisitos (una vez)

En el Mac (ya instalado en este equipo):

```sh
brew install rustup llvm nasm   # nasm: ensamblador SIMD de OpenH264 para x86 (¡imprescindible!)
rustup default stable
rustup target add x86_64-pc-windows-msvc
cargo install --locked cargo-xwin
```

Rust desde Homebrew/rustup queda en `/opt/homebrew/opt/rustup/bin` y
`~/.cargo/bin`; añádelos al `PATH` en `~/.zshrc` si `cargo` no aparece:

```sh
export PATH="/opt/homebrew/opt/rustup/bin:$HOME/.cargo/bin:$PATH"
```

## 1. Compilar

```sh
# Agente para Windows (cross-compile desde el Mac)
cargo xwin build --release --target x86_64-pc-windows-msvc -p vv-agent
# -> target/x86_64-pc-windows-msvc/release/vv-agent.exe

# Viewer para el Mac
cargo build --release -p vv-viewer
```

## 2. Arrancar el servidor de señalización (Mac)

```sh
cd services/signaling && npm install && npm run dev
# [signaling] listening on ws://0.0.0.0:8080
```

Averigua la IP del Mac en la red local:

```sh
ipconfig getifaddr en0      # p. ej. 192.168.1.9
```

> macOS puede preguntar si permites conexiones entrantes a `node`: acepta.

## 3. Ejecutar el agente (PC Windows)

Copia `vv-agent.exe` al PC (USB, carpeta compartida, AirDrop a OneDrive…) y en
PowerShell:

```powershell
.\vv-agent.exe --server ws://192.168.1.9:8080
```

Verás el ID y una contraseña de un solo uso:

```
  ┌───────────────────────────────────────┐
  │  ID:          482 913 775             │
  │  Contraseña:  k7mq2xpa                │
  └───────────────────────────────────────┘
```

Windows Defender Firewall preguntará por el acceso a la red: permite **redes
privadas** (WebRTC necesita UDP entrante).

El agente puede quedarse abierto: si el servidor de señalización aún no está
arrancado, se reinicia o se cae la red, avisa (`Sin conexión con el
servidor... Reintentando en N s`) y vuelve a registrarse solo con el mismo ID.
Una sesión en curso no se corta por ello.

**Modo desatendido** (para no tener que ir al PC a aceptar cada sesión — sigue
exigiendo contraseña y sigue mostrando el indicador de sesión):

```powershell
$env:VV_UNATTENDED_PASSWORD = "una-contraseña-larga"
.\vv-agent.exe --server ws://192.168.1.9:8080 --id 111222333
```

## 4. Conectar desde el Mac

```sh
./target/release/vv-viewer --server ws://192.168.1.9:8080 --id "482 913 775"
# Pide la contraseña; en modo asistido el PC muestra un diálogo de consentimiento.
```

El diálogo aparece encima de todo, pero puede no tomar el teclado si hay otra
ventana activa: lo seguro es pulsar **Sí** con el mouse. Si el viewer deja de
esperar (lo cierras, o pasan 90 s sin respuesta), el diálogo se cierra solo y
la consola del agente lo indica.

Controles:

- El mouse y el teclado van al PC remoto mientras la ventana tiene el foco.
- **Cmd** se envía como **Ctrl** (Cmd+C / Cmd+V funcionan en Windows). Usa
  `--raw-cmd` para enviarlo como tecla Windows.
- Cerrar la ventana termina la sesión. En el PC, cerrar la consola o pulsar
  Ctrl+C también la termina.

### Copiar y pegar entre los dos equipos

El texto del portapapeles se comparte en los dos sentidos:

- **Del Mac al PC:** copia en el Mac, haz clic en la ventana del viewer (al
  recibir el foco envía lo copiado) y pega en el PC con Cmd+V.
- **Del PC al Mac:** copia dentro de la sesión (Cmd+C) y pega en cualquier
  aplicación del Mac.

Solo texto, hasta unos 60 KB. El agente comparte únicamente lo que se copie
**durante** la sesión; lo que hubiera antes en el portapapeles del PC no se
envía. Para desactivarlo, arranca el agente o el viewer con `--no-clipboard`.

### Si la sesión se corta

En **modo desatendido** el viewer se reconecta solo: la ventana muestra
`Reconectando...` con la última imagen y reintenta durante 2 minutos (cambio de
red, el agente reiniciándose, el PC sin responder un rato). Un corte sin aviso
tarda unos 30 s en detectarse. Con `--no-reconnect` no lo intenta.

En modo asistido (contraseña de un solo uso y diálogo de consentimiento) la
sesión termina y hay que conectar de nuevo con la contraseña nueva.

Cerrar el agente (Ctrl+C o cerrar su ventana) es distinto de un corte: avisa
al viewer, que da la sesión por terminada y **no** vuelve a entrar aunque el
agente se abra otra vez.

## 5. Probar el fallback por TURN (criterio MVP #8)

```sh
cd infra
VV_PUBLIC_IP=192.168.1.9 VV_TURN_PASS=una-clave docker-compose up -d coturn
```

Como en una prueba LAN los peers están en 192.168.x, comenta en
`infra/coturn/turnserver.conf` cualquier `denied-peer-ip` que cubra tu red (por
defecto no se bloquea 192.168.0.0/16).

Fuerza el relay en ambos lados con `--relay-only`:

```powershell
.\vv-agent.exe --server ws://192.168.1.9:8080 --turn turn:192.168.1.9:3478 --turn-user versaviewer --turn-pass una-clave --relay-only
```

```sh
./target/release/vv-viewer --server ws://192.168.1.9:8080 --id ... \
  --turn turn:192.168.1.9:3478 --turn-user versaviewer --turn-pass una-clave --relay-only
```

Los logs muestran `local ICE candidate types: relay`.

## 6. Prueba de humo automática (sin ventana)

Para comprobar todo en el Mac de una vez (sesión, reinicio del servidor,
reconexión, cierre del agente...) está `scripts/local-e2e.sh`; ver
[docs/README.md](README.md). El viewer sin ventana que usa también se puede
lanzar a mano contra el PC:

```sh
cargo run --release -p vv-engine --example headless_viewer -- \
  ws://192.168.1.9:8080 111222333 una-contraseña-larga 10
# RESULT frames=... size=1920x1080 avg_fps=...
```

## Vídeo: tubería GPU (Windows)

El agente usa por defecto la GPU para escalar y codificar (ver ADR-0007). En la
consola aparece qué se está usando:

```
video pipeline ready backend="gpu" adapter="..." encoder="Intel® Quick Sync Video H.264 Encoder MFT" ...
stream stats (gpu) fps=... capture_ms=... readback_ms=... encode_ms=...
```

Opciones para diagnosticar:

| Opción | Efecto |
|---|---|
| `--encoder hardware` | Exige encoder por hardware (falla si no hay) |
| `--encoder software` | Escalado en GPU + OpenH264 |
| `--no-gpu` | Todo en CPU, como en la Fase 0 |

### Autotest: comprobar el vídeo de un PC con un solo comando

```powershell
.\vv-agent.exe --self-test
```

No necesita servidor, ni el Mac, ni red: el agente abre sesiones completas
contra sí mismo (captura, codificación, WebRTC local y decodificación) y deja
el resultado en `vv-report.txt`, en la carpeta desde la que se ejecuta. Nada
sale del equipo y el informe no contiene imágenes de la pantalla.

- Si la tubería GPU está disponible hace tres pruebas de 12 s: GPU con el
  codificador automático (por hardware si funciona), GPU con OpenH264 y CPU.
  Si no, solo la de CPU.
- Mientras dura desplaza texto por la consola para que haya movimiento que
  capturar: no minimices ni tapes esa ventana.
- El informe incluye lo mismo que `--probe`, las líneas `video pipeline ready`
  y `stream stats` de cada prueba y un resumen con los fps recibidos. El código
  de salida es 0 si todas recibieron vídeo.

No cubre el control (el viewer interno no envía mouse ni teclado), el diálogo
de consentimiento, el portapapeles ni la conexión real entre dos equipos.
`--self-test-seconds N` cambia la duración de cada prueba.

## Solución de problemas

| Síntoma | Causa probable |
|---|---|
| `device offline` | El agente no está conectado al mismo servidor / ID mal escrito. Tras reiniciar el servidor el agente tarda hasta 30 s en volver. |
| `... (no se pudo reconectar)` | La sesión se cortó y el equipo remoto no volvió en 2 minutos. Comprueba que el agente sigue abierto y conecta de nuevo. |
| `protocol mismatch` / `unsupported protocol` | Agente, viewer y servidor son de versiones distintas: actualiza los tres (recompila y copia de nuevo `vv-agent.exe`). |
| Se queda en "Negociando conexión WebRTC" | Firewall de Windows bloqueando UDP; permite el exe en redes privadas. |
| El título dice `Pantalla protegida en el equipo remoto` y la imagen no se mueve | Windows muestra allí un aviso de permisos (UAC), el inicio de sesión o Ctrl+Alt+Supr. El agente no puede verlo ni manejarlo: alguien tiene que cerrarlo en el PC. La sesión sigue y el vídeo vuelve solo (ver abajo). |
| El mouse no actúa sobre el Administrador de tareas | UIPI: un agente no elevado no puede inyectar en ventanas elevadas. |
| Logs más detallados | `RUST_LOG=debug` (o `$env:RUST_LOG="debug"` en PowerShell). |

## Limitaciones conocidas de la Fase 0

- Solo el monitor principal. En Windows se captura con DXGI Desktop
  Duplication (GDI como respaldo); las pantallas mayores de 1920×1200 se
  reducen antes de codificar (`--max-width/--max-height`). H.264 por software.
- La captura es **por cambios** en todos los sistemas: con la pantalla quieta
  no se envían frames, así que los fps del título bajan a 0. Es lo esperado.
  Justo al quedarse quieta la imagen se envían unos pocos frames más, que la
  afinan (ADR-0012).
- El cursor remoto no se dibuja en el vídeo; se ve el cursor del Mac.
- Los logs `stream stats` (agente) y `receive stats` (viewer) muestran fps y
  milisegundos por etapa (captura, conversión, codificación, decodificación).
- No ve ni controla las **pantallas protegidas** de Windows: el aviso de
  permisos (UAC), el inicio de sesión y Ctrl+Alt+Supr. Mientras una está en
  pantalla la sesión sigue, la imagen queda como estaba, el teclado y el mouse
  no llegan y el viewer lo indica en el título. La cortina de bloqueo (reloj y
  fondo) sí se ve, pero no se puede iniciar sesión desde el viewer: un PC
  bloqueado no sirve para acceso desatendido. Verlas y manejarlas requiere el
  agente como **servicio de Windows** (ADR-0013, Fase 2).
- Al empezar una sesión el agente enciende la pantalla del PC si estaba
  apagada. Durante la sesión no la mantiene despierta: si solo miras, acabará
  apagándose y la imagen se quedará quieta hasta que muevas el mouse.
- La conexión se establece en ~0,3 s en LAN; si el servidor STUN/TURN no
  responde, ~0,3 s más por lado en lugar de los 4 s de antes (ADR-0008).
- El portapapeles solo comparte texto (sin imágenes ni archivos).
- Sin audio ni transferencia de archivos (fases 6–7).
- La señalización usa `ws://` sin TLS. La contraseña no viaja por ella y los
  SDP van firmados, así que quien escuche o manipule la red no puede obtener
  la contraseña ni meterse en una sesión (ADR-0011). Sí puede ver los ID y las
  direcciones de red de los equipos, e impedir que se conecten. La Fase 2
  añade `wss://`.
