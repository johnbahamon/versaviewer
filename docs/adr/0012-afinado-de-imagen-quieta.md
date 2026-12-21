# ADR-0012: Afinar la imagen cuando la pantalla se queda quieta

- Estado: Aceptado para la tubería de CPU (2026-12-21). La tubería GPU queda
  pendiente de validarse en hardware real.

## Contexto
La captura es por cambios: con la pantalla quieta no se codifica nada, así que
la calidad con la que salió el último frame es la que se queda en el viewer. El
análisis de RustDesk proponía su "static refresh": recodificar el último frame
unas decenas de veces para afinar la imagen.

Antes de implementarlo se midió con nuestro codificador (OpenH264, contenido
tipo pantalla a 1280×720, calidad en dB de PSNR frente al original):

| Situación | Recodificar la imagen quieta |
|---|---|
| Tras movimiento normal (6 Mbit/s) | No aporta: 40,2 dB antes y después; cada pasada son 13 bytes vacíos |
| Primer frame de una sesión (6 Mbit/s) | 36,5 → 39,9 dB en 2 pasadas (9,5 kB; el keyframe costó 134 kB) |
| Primer frame de una sesión (1,5 Mbit/s) | 33,9 → 37,5 dB en unas 20 pasadas |
| Keyframe pedido a mitad de sesión (6 Mbit/s) | El keyframe baja de 40,2 a 35,9 dB; las pasadas lo recuperan |

Es decir: la propuesta tal cual no servía, pero destapó el caso que sí
importa. Un keyframe se codifica desde cero con la parte de bitrate de un solo
frame y sale claramente más basto, y es justo lo que abre cada sesión y sigue
a cada reconexión y a cada pérdida de paquetes, muchas veces sobre una
pantalla en la que luego no se mueve nada.

## Decisión
1. **Recodificar la imagen quieta hasta que el codificador no tenga nada que
   añadir.** Tras cada imagen nueva (o keyframe), si no llega otra, se vuelve a
   codificar la misma al ritmo normal de frames. El propio codificador avisa de
   que ha terminado con un frame de pocos bytes: dos pasadas seguidas de 64
   bytes o menos y se para. Tope de 45 pasadas (1,5 s a 30 fps).
   Tras movimiento normal eso son dos pasadas vacías (26 bytes) y nada más.
2. **La captura por sondeo también es por cambios.** El respaldo `xcap`
   (macOS, Linux, GDI en Windows) entregaba un frame en cada sondeo aunque la
   pantalla no hubiera cambiado, y todos se codificaban. Ahora cada captura se
   compara byte a byte con la anterior y solo una imagen distinta es un frame,
   igual que con DXGI. En una sesión real en el Mac con la pantalla casi quieta
   el tráfico bajó de unos 1.200 kbit/s a entre 170 y 460.

Se compara byte a byte, y no con un muestreo o una suma rápida, porque un
escritorio remoto no puede permitirse perder un cambio pequeño (un carácter
tecleado, el cursor de texto parpadeando).

## Alcance
- Solo la tubería de CPU. En la tubería GPU el bucle es otro y el codificador
  por hardware puede comportarse distinto (por ejemplo, rellenar hasta el
  bitrate constante en vez de emitir frames vacíos, con lo que nunca "avisaría"
  de que ha terminado). No se toca hasta poder ejecutarla en un equipo real.

## Consecuencias
- Con la pantalla quieta los fps bajan a 0 también en macOS y Linux: es lo
  esperado, como ya ocurría en Windows.
- Cada cambio aislado cuesta dos codificaciones extra que no producen datos.
  Con movimiento continuo no hay pasadas: siempre hay un frame nuevo esperando.
- La comparación de cada captura cuesta una pasada sobre la imagen (unos pocos
  milisegundos) y mantiene una copia del último frame en memoria.

## Cómo se comprueba
- `crates/vv-codec/tests/still_picture.rs` fija el comportamiento del
  codificador del que depende esto: el keyframe sale más basto, las pasadas lo
  mejoran al menos 2 dB y tras movimiento no queda nada que afinar.
- `vv-engine::refine` tiene los tests del criterio de parada.
- En una sesión real, con `RUST_LOG=info,vv_engine=debug` el agente registra
  `still picture refined passes=N bytes=B`.
