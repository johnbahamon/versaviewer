# Arquitectura de VersaViewer

Estado: **Fase 0 implementada** (prueba de viabilidad Windows ← Mac). Las
secciones marcadas *(objetivo)* describen la arquitectura final del blueprint.

## 1. Vista general

```mermaid
flowchart LR
  subgraph Viewer["Viewer (Mac)"]
    VUI["vv-viewer<br/>winit + softbuffer"] --> VE["vv-engine::viewer"]
  end
  subgraph Agent["Agente (Windows)"]
    AE["vv-engine::agent"] --> CAP["vv-capture"]
    AE --> COD["vv-codec (OpenH264)"]
    AE --> INP["vv-input (SendInput)"]
  end
  SIG["Señalización<br/>Node + ws"]
  TURN["coturn (TURN)"]
  VE <-- "WebSocket: connect / SDP / candidatos ICE" --> SIG
  AE <-- "WebSocket: register / SDP / candidatos ICE" --> SIG
  VE <== "WebRTC P2P: vídeo H.264 + DataChannel control (DTLS)" ==> AE
  VE -. "fallback relay" .- TURN -. "fallback relay" .- AE
```

Principios aplicados (blueprint §2):

1. **Motor separado de la UI**: `vv-engine` no depende de ninguna librería
   gráfica; la UI recibe eventos por callback y envía input por un canal.
2. **Núcleo reutilizable**: todo en crates Rust; Flutter lo consumirá vía FFI.
3. **Adaptadores nativos** detrás de traits: `ScreenCapturer`, `InputInjector`.
4. **P2P primero, TURN como fallback**, y **el vídeo nunca pasa por el backend**.

## 2. Componentes (crates)

```mermaid
flowchart TB
  apps["apps/vv-agent · apps/vv-viewer"] --> engine["vv-engine<br/>sesiones, credenciales, consentimiento"]
  engine --> transport["vv-transport<br/>WebRTC, señalización, RTP H.264"]
  engine --> capture["vv-capture<br/>trait ScreenCapturer"]
  engine --> codec["vv-codec<br/>H.264 enc/dec"]
  engine --> input["vv-input<br/>trait InputInjector + keymap"]
  engine --> clipboard["vv-clipboard<br/>trait Clipboard + sincronización"]
  transport --> protocol["vv-protocol<br/>mensajes signal + control"]
  input --> protocol
```

| Crate | Responsabilidad | Fase 0 | Siguiente paso |
|---|---|---|---|
| `vv-protocol` | Mensajes JSON de señalización y de control (versión 2) | ✅ | Versionado/negociación de capacidades |
| `vv-capture` | Captura de pantalla por cambios | DXGI Desktop Duplication (Windows), `xcap` con detección de cambios (resto / respaldo) | Dirty rects, cursor, multi-monitor |
| `vv-codec` | Conversión I420 multihilo con reducción por área + H.264 Annex-B | OpenH264 SW, máx. 1920×1200 | Media Foundation/NVENC/QSV, VideoToolbox |
| `vv-gpu` | Tubería GPU Windows: escalado D3D11 + H.264 por hardware (Media Foundation) | ✅ (pendiente de validar en HW real) | Decodificación HW en el viewer, cursor, multi-monitor |
| `vv-input` | Inyección de input con teclas físicas (W3C `code`) | SendInput (Win), enigo (otros) | Multi-monitor, SAS vía servicio |
| `vv-clipboard` | Portapapeles de texto del SO y lógica de qué se comparte (ADR-0009) | `arboard`; contador de cambios en Windows | Imágenes y archivos (transferencia al pegar) |
| `vv-transport` | WebRTC (webrtc-rs 0.21), ICE con trickle (ADR-0008), reensamblado RTP, cliente WS con keep-alive, relay de señalización en proceso para el autotest | ✅ | Jitter buffer, BWE → bitrate |
| `vv-engine` | Orquestación agente/viewer, OTP, rate limit, consentimiento, afinado de la imagen quieta (ADR-0012), reconexión del agente a la señalización (ADR-0008) y de la sesión (ADR-0010), autotest (`vv-agent --self-test`: sesión completa en un solo proceso) | ✅ | FFI para Flutter |
| `services/signaling` | Presencia + broker de sesiones + relay de SDP y candidatos ICE | Node `ws` | NestJS + Redis + JWT + auditoría |

## 3. Secuencia de conexión

```mermaid
sequenceDiagram
  participant V as Viewer (Mac)
  participant S as Señalización
  participant A as Agente (Windows)
  participant U as Usuario local
  A->>S: register {device_id}
  S-->>A: registered
  V->>S: connect {device_id, hello}
  S->>A: connect_request {session_id, hello}
  A->>S: challenge
  S-->>V: challenge
  Note over V,A: intercambio de clave con la contraseña (SPAKE2): no viaja
  V->>S: proof
  S->>A: proof
  A->>A: comprobar la prueba (límite de intentos)
  A->>U: ¿Permitir acceso? (MessageBox)
  U-->>A: Sí
  A->>S: accept {proof}
  S-->>V: accepted {proof}
  V->>V: comprobar que el agente también conoce la contraseña
  V->>V: crear PeerConnection, recolectar ICE (máx. 300 ms)
  V->>S: sdp (offer + candidatos, firmado con la clave de sesión)
  S->>A: sdp (offer)
  A->>A: comprobar la firma, crear PeerConnection + track H.264
  A->>S: sdp (answer + candidatos, firmado)
  S->>V: sdp (answer)
  V->>V: comprobar la firma
  V-->>A: ICE checks → DTLS (P2P o TURN)
  Note over V,A: candidatos tardíos: candidate (trickle), en ambos sentidos
  A->>V: RTP H.264 (vídeo)
  V->>A: DataChannel "control": request_keyframe, mouse/teclado
  Note over V,A: clipboard (texto) en ambos sentidos por el mismo canal
  V->>A: bye
  A->>S: hangup
  A->>A: soltar teclas pulsadas, rotar OTP
```

Correspondencia con el flujo del blueprint §5: los pasos 1–2 (autenticación de
usuario y permisos) y 6 (credenciales temporales emitidas por backend) se
sustituyen en la Fase 0 por el OTP generado por el agente; llegan en la Fase 2.

El agente se mantiene registrado: si la señalización no responde o la conexión
cae, reintenta con espera creciente (1–30 s) con el mismo ID y contraseña. Una
sesión ya establecida no depende de la señalización y continúa (ADR-0008).

Si lo que se pierde es la sesión, el viewer repite esta misma secuencia por sí
solo durante un máximo de 2 min, siempre que el agente lo permita (acceso
desatendido). Una sesión que requiere consentimiento no se retoma (ADR-0010).

## 4. Protocolo

- **Señalización** (`crates/vv-protocol/src/signal.rs`, espejo en
  `services/signaling/src/protocol.ts`): JSON con etiqueta `type` en snake_case.
  Versión 3; el servidor rechaza a los clientes de otra versión. La 2 añadió
  `candidate`; la 3 saca la contraseña de la señalización: `hello`/`challenge`
  (intercambio de clave), `proof` y SDP firmado (ADR-0011).
- **Control** (DataChannel `control`, fiable y ordenado,
  `crates/vv-protocol/src/control.rs`):
  - Coordenadas **normalizadas** `[0,1]` → independientes de resolución y DPI.
  - Teclas por **posición física** (W3C `KeyboardEvent.code`); la distribución
    del teclado remoto decide el carácter.
  - `request_keyframe` cuando el viewer detecta pérdida de paquetes.
  - `session_info { reconnect }` del agente al abrirse el canal: si el viewer
    puede retomar la sesión por su cuenta tras un corte (ADR-0010).
  - `clipboard { text }` en ambos sentidos: texto con saltos `\n`, máx.
    60 000 bytes codificado (ADR-0009).
  - `screen_blocked { blocked }` del agente cuando Windows pone delante una
    pantalla que no puede capturar ni controlar, y cuando la quita (ADR-0013).
- **Vídeo**: H.264 Constrained Baseline (`42e01f`, packetization-mode 1) sobre
  RTP; el viewer reensambla por marker bit y descarta hasta el próximo IDR al
  detectar huecos de secuencia.

## 5. Modelo de hilos

| Hilo | Agente | Viewer |
|---|---|---|
| Tokio (red) | señalización, PeerConnection, envío RTP | señalización, PeerConnection |
| `vv-capture` | captura + codificación (backpressure, nunca descarta frames codificados) | — |
| `vv-input` | inyección (los handles del SO están ligados a su hilo) | — |
| `vv-decoder` | — | decodificación H.264 |
| Principal | — | bucle de eventos winit (obligatorio en macOS) |

## 6. Seguridad (Fase 0)

| Control del blueprint §6 | Estado |
|---|---|
| Cifrado del contenido | ✅ DTLS-SRTP / DTLS-SCTP (WebRTC) |
| Credenciales temporales | ✅ OTP de 8 caracteres (CSPRNG), rota tras cada sesión |
| La contraseña no sale de los equipos | ✅ Intercambio de clave autenticado (SPAKE2) y prueba mutua; el servidor la retransmite sin poder leerla (ADR-0011) |
| Nadie en medio de la sesión | ✅ SDP firmado con la clave de sesión: una huella DTLS cambiada por el camino se detecta |
| Protección contra fuerza bruta | ✅ Una contraseña por intento, sin comprobación fuera de línea. Agente: bloqueo exponencial tras 5 fallos. Servidor: límite de intentos por IP |
| Consentimiento explícito | ✅ Diálogo nativo, siempre encima (Windows). Se retira solo si el viewer deja de esperar la respuesta: lo que se acepta es siempre la solicitud que está en pantalla |
| Indicador visible de sesión | ✅ Título de consola + banner (Fase 1: icono de bandeja + borde) |
| Validación de mensajes | ✅ Esquema estricto en el servidor; solo los miembros de una sesión pueden enviarle SDP |
| Liberación de input al terminar | ✅ `release_all` al cerrar la sesión o perder el foco |
| Pantallas protegidas de Windows (UAC, inicio de sesión) | ⏳ No se ven ni se controlan; la sesión sigue y el viewer avisa (`screen_blocked`, ADR-0013). Verlas requiere el agente como servicio |
| El usuario remoto puede terminar la sesión | ✅ Cerrar el agente despide al viewer (`bye`), que no reintenta (ADR-0010) |
| Portapapeles | ✅ Solo texto y solo lo copiado durante la sesión (agente) o al enfocar la ventana (viewer); avisado en el consentimiento; `--no-clipboard` lo desactiva |
| Autenticación mutua de dispositivos | ⏳ Fase 2: par de claves por dispositivo (hoy la autenticación mutua es por contraseña) |
| RBAC, auditoría, MFA, OIDC | ⏳ Fase 2 / Fase 11 |
| Señalización TLS | ⏳ Fase 2 (`wss://`). Sin ella se ven los ID y las direcciones de red y se puede negar el servicio, pero no obtener la contraseña ni entrar en la sesión |
| Actualizaciones firmadas | ⏳ Fase 12 |

No se implementa: ejecución oculta, persistencia encubierta ni evasión de
permisos del SO (blueprint §6).

## 7. Hoja de ruta

| Fase | Contenido |
|---|---|
| **0** ✅ | Prueba de viabilidad: agente Windows, viewer Mac, P2P/TURN, control |
| 1 (en curso) | Rendimiento: ✅ DXGI, ✅ escalado en GPU + encoder HW (ADR-0007), ✅ captura/codificación en paralelo, ✅ trickle ICE y ✅ reconexión del agente (ADR-0008); pendiente: validar la tubería GPU en hardware real, decodificación HW en el viewer, jitter buffer, adaptación de bitrate, icono de bandeja |
| 2 | Backend NestJS (auth OIDC, dispositivos, sesiones, TURN REST credentials), `wss://`, agente como servicio de Windows (UAC, inicio de sesión, Ctrl+Alt+Supr; diseño en ADR-0013) |
| 3 | ✅ Portapapeles de texto (ADR-0009) y ✅ reconexión automática de la sesión (ADR-0010), adelantados; pendiente: multi-monitor |
| 4+ | Transferencia de archivos, agentes macOS/Linux, móviles, gestión empresarial (orden del blueprint §8) |
