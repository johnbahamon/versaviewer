# ADR-0010: Reconexión automática de la sesión

- Estado: Aceptado (2026-12-21). Probado en macOS; pendiente de probar en
  Windows real.

## Contexto
Si la sesión se cortaba (cambio de red, el agente reiniciándose, el equipo
remoto sin responder), el viewer quedaba en "Desconectado" y había que volver a
lanzarlo con el ID y la contraseña.

## Decisión
El viewer vuelve a pedir la sesión por sí mismo cuando se pierde, con estas
reglas:

1. **Solo si el agente lo permite.** Al abrirse el canal de control el agente
   envía `session_info { reconnect }`. Es `true` únicamente en acceso
   desatendido, donde la misma contraseña abre la siguiente sesión. Con
   consentimiento por sesión es `false`: una sesión caída termina, porque
   retomarla exigiría que alguien la aceptara otra vez y la contraseña de un
   solo uso ya ha rotado. Un viewer que no recibe el mensaje (agente antiguo)
   asume que no puede.
2. **Solo lo que se perdió, no lo que se cerró.** Se reintenta tras: conexión
   P2P fallida, canal de control cerrado, `hangup` del servidor, señalización
   inalcanzable, y los rechazos `device offline` y `busy`. No se reintenta si
   el usuario cierra el viewer, si el remoto se despide (`bye`) ni ante un
   rechazo que no se arregla solo (credenciales, límite de intentos, versión).
3. **Durante un tiempo limitado.** Reintentos a 1, 2, 4, 8 y luego cada ~10 s,
   hasta `ViewerConfig::reconnect_window` (2 min por defecto). Una sesión que
   vuelve y dura al menos 10 s abre una ventana nueva; una que cae antes sigue
   contando en la misma, así que una sesión que no se sostiene acaba rindiéndose.
4. **El primer intento no cambia:** si falla, se informa y no se reintenta.

Al reconectar, la respuesta del agente se espera 15 s en lugar de los 90 s del
consentimiento: nadie tiene que aceptar, así que si no contesta es que el
servidor aún no se ha enterado de que no está.

## Consecuencias
- Detectar un corte "en silencio" (sin cierre de conexión) tarda unos 30 s: son
  los tiempos por defecto de ICE (5 s hasta *disconnected* y 25 s más hasta
  *failed*). No se acortan porque en ese margen la conexión se recupera sola
  de los cortes breves.
- Si quien pierde la red es el viewer, el agente puede seguir `busy` hasta que
  su propio ICE falle (otros ~30 s); el viewer reintenta mientras tanto.
- **Cerrar el agente es un final a propósito.** Al cerrarlo (Ctrl+C, cerrar la
  consola, cerrar sesión o apagar Windows) envía `bye` al viewer y espera a
  que cuelgue antes de salir, así que el viewer no reintenta aunque el agente
  se vuelva a abrir enseguida. Lo que sí se reintenta es lo que no puede
  despedirse: un agente que muere de golpe o un equipo que pierde la red.
- `--no-reconnect` en el viewer lo desactiva.

## Medido en el Mac (agente y viewer en el mismo equipo)

| Caso | Resultado |
|---|---|
| El agente muere y se arranca 4 s después | vídeo de vuelta 2,7 s después del arranque |
| El agente deja de responder 45 s | corte detectado a los 28 s; vídeo de vuelta 5,5 s después de que respondiera |
| Sesión con consentimiento, el agente muere | termina sin reintentar |
| El agente se cierra con Ctrl+C o SIGTERM | sale en 0,13 s; el viewer termina sin reintentar |
