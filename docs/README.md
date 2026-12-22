# Documentación de VersaViewer

- [Guía Fase 0: ver un PC Windows desde el Mac](guia-fase0.md)
- [Arquitectura, protocolo, seguridad y hoja de ruta](arquitectura.md)
- Blueprint original: [../readme.md](../readme.md)

## ADR

| # | Decisión |
|---|---|
| [0001](adr/0001-rust-core-flutter-ui.md) | Núcleo en Rust, UI Flutter, Kotlin/Swift solo para adaptadores |
| [0002](adr/0002-webrtc-rs.md) | WebRTC con webrtc-rs 0.21 |
| [0003](adr/0003-h264-openh264.md) | H.264 con OpenH264 en la Fase 0 |
| [0004](adr/0004-seguridad-fase0.md) | Seguridad Fase 0: OTP y consentimiento en el agente |
| [0005](adr/0005-input-teclas-fisicas.md) | Input con teclas físicas y coordenadas normalizadas |
| [0006](adr/0006-senalizacion-fase0.md) | Señalización mínima Node + ws |
| [0007](adr/0007-tuberia-gpu.md) | Tubería de vídeo en GPU en Windows (D3D11 + Media Foundation) |
| [0008](adr/0008-ice-y-reconexion.md) | Candidatos ICE con espera acotada + trickle; reconexión del agente |
| [0009](adr/0009-portapapeles.md) | Portapapeles compartido (texto) |
| [0010](adr/0010-reconexion-de-sesion.md) | Reconexión automática de la sesión |
| [0011](adr/0011-autenticacion-sin-enviar-la-contrasena.md) | La contraseña no viaja: intercambio de clave autenticado y SDP firmado |
| [0012](adr/0012-afinado-de-imagen-quieta.md) | Afinar la imagen cuando la pantalla se queda quieta |
| [0013](adr/0013-pantallas-protegidas-y-servicio-de-windows.md) | Pantallas protegidas de Windows (UAC, inicio de sesión): aviso al viewer hoy, agente como servicio después |

## Desarrollo

```sh
cargo test --workspace                     # Rust (incluye loopback WebRTC, reconexión y suplantación)
cargo clippy --workspace --all-targets
(cd services/signaling && npm test)        # señalización
cargo xwin build --release --target x86_64-pc-windows-msvc -p vv-agent
cargo run --release -p vv-agent -- --self-test   # sesión completa en este equipo, sin servidor
scripts/local-e2e.sh --quick               # sesiones reales en este equipo (ver abajo)
```

### Pruebas de punta a punta en un solo equipo

`scripts/local-e2e.sh` arranca el servidor de señalización real, el agente real
y un viewer sin ventana en `127.0.0.1`, y comprueba una sesión de verdad por
escenario. Hecho para macOS (necesita permiso de grabación de pantalla para la
terminal desde la que se lanza).

| Escenario | Comprueba |
|---|---|
| `session` | Una sesión normal entrega vídeo |
| `wrong-password` | El agente rechaza una contraseña incorrecta; la correcta sigue funcionando (ADR-0011) |
| `stun-unreachable` | Un STUN que no responde no retrasa la conexión (ADR-0008) |
| `signaling-restart` | El agente se vuelve a registrar tras reiniciar el servidor; una sesión en curso lo sobrevive |
| `reconnect-crash` | El viewer vuelve solo cuando el agente muere y arranca de nuevo (ADR-0010) |
| `assisted` | Una sesión con consentimiento no se retoma sola |
| `consent-withdrawn` | La pregunta de consentimiento que ya nadie espera se retira; un «sí» tardío no deja entrar a nadie |
| `split` | Escritorio y red separados por un canal, como en el servicio de Windows (ADR-0013) |
| `goodbye` | Cerrar el agente termina la sesión del viewer sin reintentos |
| `self-test` | `vv-agent --self-test` pasa y escribe su informe |
| `signaling-frozen` (lento) | El agente detecta un servidor que deja de responder y se recupera |
| `reconnect-freeze` (lento) | El viewer detecta un agente que deja de responder y vuelve |
| `clipboard` (opcional) | El texto se comparte en los dos sentidos, sin eco y sin filtrar lo copiado antes |

Sin argumentos ejecuta todos menos `clipboard` (unos 4 min); `--quick` omite
los lentos (algo más de 1 min). `clipboard` usa el portapapeles real del equipo
y restaura lo que había como texto plano, por eso hay que pedirlo con
`--clipboard` o por su nombre. No se inyecta mouse ni teclado y solo se detienen
los procesos que arranca el propio script. Si algo falla, indica qué
comprobación y dónde quedan los logs.

El lado Windows lo cubre el CI con `scripts/windows-smoke.ps1` y el autotest.
