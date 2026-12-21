# ADR-0009: Portapapeles compartido (texto)

- Estado: Aceptado (2026-12-21). Probado en macOS; pendiente de probar en
  Windows real.

## Decisión
Copiar y pegar texto entre el viewer y el equipo remoto, en los dos sentidos,
con un mensaje `clipboard { text }` en el DataChannel `control` (cifrado
extremo a extremo; el servidor de señalización nunca lo ve).

Los dos lados no se comportan igual, a propósito:

| Lado | Cuándo envía su portapapeles | Por qué |
|---|---|---|
| Agente | Al copiarse algo **durante** la sesión (lo vigila cada 300 ms) | Lo que la persona copió antes de la sesión (una contraseña, por ejemplo) no era para el técnico: nunca sale del equipo |
| Viewer | Cuando su ventana **recibe el foco** (y al conectar, si lo tiene) | Es el momento en que puede venir un pegado en el remoto; lo que se copia para otra aplicación con la sesión abierta en segundo plano no se envía |

Lo recibido se aplica siempre al portapapeles local, y un texto recibido nunca
se devuelve a su origen (se recuerda su huella, no el texto).

## Detalles
- **Solo texto.** Imágenes y archivos no se comparten; un portapapeles vacío o
  sin texto no borra el del otro lado.
- **Saltos de línea:** viajan como `\n` y se convierten a `\r\n` al aplicarlos
  en Windows.
- **Límite:** 60 000 bytes ya codificado (el DataChannel admite mensajes de
  64 KiB). Un texto mayor no se envía y queda un aviso en el log.
- **Windows:** los cambios se detectan con `GetClipboardSequenceNumber`, que no
  abre el portapapeles; solo se abre para leer tras un cambio. Sondear
  abriéndolo puede hacer fallar el copiado de otras aplicaciones.
- **Consentimiento:** el diálogo del agente avisa de que el técnico recibirá el
  texto copiado durante la sesión. `--no-clipboard` lo desactiva en cualquiera
  de los dos lados.
- El motor recibe el portapapeles como una fuente inyectable
  (`ClipboardSource`), así que las pruebas usan uno en memoria y la futura app
  Flutter puede aportar el suyo.

## Alternativas descartadas
- **Sincronizar siempre en los dos sentidos** (como hacen por defecto otras
  herramientas): más simple, pero envía al otro equipo cualquier cosa que se
  copie mientras haya sesión.
- **Anunciar formatos y transferir al pegar** (como RDP): es lo más privado,
  pero exige render diferido en cada sistema operativo; queda para cuando se
  añadan imágenes y archivos.

## Consecuencias
- No cambia la versión del protocolo: un extremo antiguo ignora el mensaje (con
  un aviso en su log).
- Tras copiar en el Mac hay que enfocar la ventana del viewer antes de pegar;
  es el gesto natural, pero copiar con la ventana ya enfocada (desde otra
  aplicación, con un atajo global) no envía nada hasta volver a enfocarla.
