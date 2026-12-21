# ADR-0011: La contraseña no viaja: intercambio de clave autenticado y SDP firmado

- Estado: Aceptado (2026-12-21). Sustituye la parte de credenciales del
  ADR-0004. Protocolo de señalización versión 3.

## Contexto
Hasta la versión 2 el viewer enviaba la contraseña al servidor de señalización
y este se la pasaba al agente para que la comprobara. Con señalización `ws://`
(sin cifrar) cualquiera que escuchara la red local la veía, incluida la
contraseña fija del modo desatendido, que da acceso permanente al equipo.
Además, quien controlara la señalización podía cambiar los SDP de los dos
lados por los suyos y quedar en medio de la sesión.

La idea de sacar la autenticación de la señalización viene del análisis de
RustDesk, que prueba la contraseña de extremo a extremo con un hash con sal y
reto.

## Decisión

1. **Intercambio de clave autenticado por contraseña (SPAKE2).** Viewer y
   agente intercambian un mensaje cada uno (`hello`, `challenge`) a través del
   servidor y obtienen la misma clave de sesión solo si usaron la misma
   contraseña. La clave queda ligada al ID del dispositivo pedido.
2. **Prueba mutua.** Cada lado demuestra al otro que tiene la clave (`proof`,
   un HMAC). El agente sabe que el viewer conoce la contraseña; el viewer sabe
   que habla con el agente de verdad y no con algo que se hace pasar por él.
3. **SDP firmado.** Oferta y respuesta llevan un HMAC con la clave de sesión.
   El SDP contiene la huella del certificado DTLS de quien lo envía y el stack
   WebRTC rechaza a un extremo cuyo certificado no coincide, así que un SDP
   firmado garantiza que el canal cifrado termina en quien conoce la
   contraseña. Un SDP cambiado por el camino se detecta y la sesión no empieza.
4. **El agente no revela nada antes de la prueba.** Solo envía su SDP (con sus
   direcciones de red) después de una prueba válida, y el diálogo de
   consentimiento solo aparece entonces: quien no sabe la contraseña no puede
   ni provocar el aviso en pantalla ni averiguar la red del equipo.

### Por qué no el hash con reto de RustDesk
Un reto-respuesta con hash deja que un agente falso (o el propio servidor)
capture una respuesta y pruebe contraseñas sin conexión; una de 8 caracteres
cae en horas. Con SPAKE2 lo que viaja no permite comprobar ninguna contraseña
sin conexión: solo se puede probar **una por intento** contra el agente real,
que cuenta los fallos y se bloquea tras cinco (30 s, y el doble cada vez).

## Qué ve ahora el servidor (o quien escuche la red)
Dos mensajes del intercambio, las pruebas y los SDP con su firma. No ve la
contraseña ni nada de lo que se pueda deducir, y no puede hacerse pasar por
ninguno de los dos lados.

Sigue viendo, mientras la señalización no use TLS: los ID de dispositivo, quién
se conecta con quién y los SDP (están firmados, no cifrados, así que las
direcciones de red son visibles). También puede negar el servicio. Eso lo
resuelve `wss://` (Fase 2), no este cambio.

## Consecuencias
- Agente, viewer y servidor deben actualizarse a la vez (versión 3).
- Una petición sin prueba ya no deja al agente ocupado indefinidamente: el
  viewer tiene 10 s para probar la contraseña y 30 s para enviar su oferta.
- La autenticación mutua de **dispositivos** con par de claves (Fase 2) sigue
  pendiente: esto autentica con la contraseña, no identifica al equipo.
- La librería `spake2` (RustCrypto) no tiene auditoría de seguridad formal. Su
  uso está aislado en `vv-engine::auth`, con pruebas de los casos de
  suplantación.

## Cómo se comprueba
`crates/vv-engine/tests/auth_flow.rs` hace de servidor malicioso:

- nada de lo que envían agente o viewer contiene la contraseña;
- una contraseña incorrecta se rechaza y cinco bloquean al agente;
- una oferta que no está firmada con la clave de sesión se rechaza sin que el
  agente llegue a responder;
- un "agente" que no conoce la contraseña no engaña al viewer, que se va sin
  enviar su oferta;
- una respuesta cambiada por el camino hace que el viewer termine la sesión;
- un viewer que nunca prueba la contraseña no deja al agente ocupado.

`scripts/local-e2e.sh wrong-password` lo comprueba con una sesión real.
