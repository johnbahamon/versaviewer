# ADR-0008: Candidatos ICE con espera acotada + trickle, y reconexión del agente

- Estado: Aceptado (2026-12-21). Sustituye el "ICE no-trickle" del ADR-0006.

## Contexto
En la Fase 0 cada lado esperaba a terminar de recolectar candidatos ICE (hasta
4 s) antes de enviar su SDP. Con un STUN/TURN lento o inalcanzable (red sin
salida a Internet, UDP filtrado) cada sesión pagaba esa espera en los dos
lados. Además el agente terminaba al perder la señalización: había que ir al
PC a relanzarlo.

## Decisión

### ICE
1. La oferta y la respuesta esperan a los candidatos como mucho
   `TransportConfig::gather_wait` (300 ms) y llevan dentro los recolectados
   hasta entonces.
2. Los que llegan después se envían uno a uno por señalización (mensaje
   `candidate`, protocolo versión 2) y se añaden al vuelo.

**Por qué no trickle puro** (enviar el SDP al instante y todos los candidatos
después): se probó y es más lento. En una ruta rápida la primera comprobación
de conectividad llega por UDP antes que el candidato del que procede, que
viaja por dos saltos de WebSocket. El agente ICE lo registra como candidato
*peer-reflexive* y el lado controlador retiene la nominación 1 s
(`prflx_acceptance_min_wait` de webrtc-rs). Medido en el Mac:

| Caso (agente y viewer en el mismo equipo) | Fase 0 | Trickle puro | Esta decisión |
|---|---|---|---|
| STUN alcanzable | 0,28 s | 1,1 s | 0,28 s |
| STUN del agente inalcanzable | 4,0 s | — | 0,41 s |

### Reconexión del agente
- El agente se mantiene registrado mientras viva el proceso: si no alcanza la
  señalización o pierde la conexión, reintenta con espera creciente (1 s → 30 s,
  ±20 %) conservando su ID y su contraseña.
- La conexión muerta "en silencio" se detecta con pings (15 s; sin tráfico en
  40 s se da por perdida).
- Un registro rechazado (p. ej. el servidor aún tiene la conexión anterior con
  ese ID) también se reintenta.
- **Una sesión activa no se corta**: vídeo y control son P2P. Solo se descartan
  las sesiones que aún se estaban negociando.
- Solo una URL inválida termina el agente: reintentar no la arregla.

## Consecuencias
- Agente, viewer y servidor deben actualizarse a la vez: los de la versión 1
  reciben `unsupported protocol` / `protocol mismatch`.
- El orden de arranque deja de importar y se puede reiniciar la señalización
  sin tocar el PC.
- Un candidato que llegue por trickle aún puede sufrir el segundo de espera
  descrito arriba; solo afecta a rutas que tardan más de 300 ms en aparecer.
- El servidor sigue avisando al otro extremo (`hangup`) cuando un participante
  pierde su WebSocket. Si lo que cae es el servidor, nadie recibe el aviso y
  la sesión continúa.
