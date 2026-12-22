# ADR-0013: Pantallas protegidas de Windows y agente como servicio

- Estado (2026-12-21):
  - **Parte 1, aceptada e implementada:** una sesión no se pierde ni deja de
    poder abrirse por una pantalla protegida o apagada, y el viewer sabe por
    qué su imagen está quieta. Comprobada en Windows con UAC, Ctrl+Alt+Supr y
    la pantalla apagada; los casos con el equipo bloqueado no se repitieron
    tras el cambio (ver «Sin verificar»).
  - **Parte 2, prototipo (2026-12-22):** agente como servicio de Windows, que
    es lo único que permite ver y controlar esas pantallas. Funciona en la VM
    con UAC y con el equipo bloqueado. Lo expuesto a la red corre sin privilegios. Antes de
    usarlo en un equipo real falta probar la tubería GPU y firmar el ejecutable.

## Contexto
Windows muestra en un escritorio aparte, el *escritorio seguro*, todo lo que
no quiere que un programa cualquiera pueda leer o manejar: el aviso de
permisos (UAC), la pantalla de inicio de sesión y la de Ctrl+Alt+Supr. Un
programa que corre como el usuario, que es lo que es hoy el agente, no puede
capturar ese escritorio ni enviarle teclado o mouse.

Hasta ahora eso era una limitación anotada pero sin medir. Se midió con una VM
de Windows 11 (compilación 26300), el agente como proceso normal del usuario y
la tubería de CPU:

| Situación | Sesión ya abierta | Sesión nueva |
|---|---|---|
| Aviso de UAC | Sigue viva. Imagen congelada en lo último que se vio, sin aviso. El teclado y el mouse del viewer no llegan. Al cerrarse el aviso el vídeo vuelve solo | (no medida antes del cambio) |
| Ctrl+Alt+Supr (pulsado en el equipo) | Igual que con UAC | (no medida) |
| Cortina de bloqueo (reloj y fondo) | Sigue viva y **se ve**: la cortina está en el escritorio del usuario | Conecta y se ve la cortina |
| Cortina de bloqueo con la pantalla ya apagada | (no medida) | **Falla**: `no initial frame from capturer` |
| Pantalla de inicio de sesión (tras levantar la cortina) | (no medida) | **Falla**: la duplicación se niega, el respaldo GDI da «Controlador no válido» |
| Inicio de sesión con la pantalla apagada | (no medida) | **Falla**: `no DXGI output at desktop origin`, y el respaldo GDI tampoco puede |

Lo que dice el agente por dentro:

- En una sesión abierta la duplicación de escritorio se pierde
  (`DXGI_ERROR_ACCESS_LOST`) y pedirla de nuevo devuelve «Acceso denegado»
  cada medio segundo mientras dura la pantalla protegida. Ya se reintentaba,
  por eso la sesión sobrevivía.
- Cada evento de teclado o mouse del viewer falla (`SendInput` inyecta 0
  eventos) y deja un aviso en el registro por evento.
- Una sesión nueva moría por otra razón: el arranque del vídeo exigía un
  primer frame en 3 segundos, y sin pantalla que capturar no llega nunca.

Dos consecuencias prácticas:

- **Soporte asistido:** en cuanto la tarea necesita permisos de administrador
  el técnico se queda sin ver ni poder pulsar «Sí», y nada le explica por qué.
- **Acceso desatendido:** un equipo sin nadie delante acaba bloqueado. Se
  puede ver la cortina un momento, pero no iniciar sesión; y con la pantalla
  ya apagada ni siquiera se puede conectar.

## Decisión

### Parte 1: no perder la sesión y decir qué pasa
1. **El agente detecta la pantalla protegida** preguntando cada 500 ms si
   puede abrir el escritorio que recibe la entrada (`OpenInputDesktop`). No
   depende de la tubería de vídeo, así que vale igual para CPU y GPU.
2. **Se lo dice al viewer** con un mensaje nuevo del canal de control,
   `screen_blocked { blocked }`, al cambiar de estado y al abrirse el canal si
   ya estaba bloqueada. El viewer lo muestra en el título de la ventana y en
   la consola. Al volver la pantalla el agente fuerza un keyframe.
   Un viewer antiguo ignora el mensaje; un agente antiguo nunca lo envía.
3. **Una sesión nueva espera a la pantalla en vez de morir.** El vídeo no
   se abre mientras haya una pantalla protegida delante (así tampoco se elige
   la tubería equivocada), y el primer frame ya no tiene plazo. Si Windows
   niega la duplicación justo al abrir, el capturador se abre igual y la
   sigue pidiendo, como ya hacía a mitad de sesión.
4. **Al empezar una sesión se despierta la pantalla** con un toque de mouse
   de un píxel de ida y vuelta. Una pantalla apagada no da nada que capturar,
   y tampoco deja ver el indicador de sesión a quien esté delante.
5. **Un solo aviso de entrada rechazada** por cada racha, no uno por evento.

Esto no permite ver ni controlar la pantalla protegida: solo deja la sesión en
pie y sin misterio. Queda sin tratar una tecla que se pulsa antes del aviso y
se suelta durante él (la suelta no llega); se resolverá con la parte 2, que
hace que la entrada sí llegue. Tampoco se mantiene despierta la pantalla
durante la sesión: si el viewer solo mira, acabará apagándose y la imagen se
quedará quieta hasta que mueva el mouse.

Comprobado en la VM con el agente nuevo:

| Prueba | Resultado |
|---|---|
| UAC durante una sesión | El viewer recibe el aviso menos de 2 s después de lanzar la orden que lo provoca, y su retirada 0,3 s después de cerrarlo; el vídeo vuelve |
| Ctrl+Alt+Supr durante una sesión | Igual: aviso a los 0,7 s, retirada a los 0,3 s |
| Sesión nueva con el UAC ya en pantalla | Conecta en 1,2 s y llega el aviso; al cerrar el UAC llegan el tamaño de pantalla y el primer frame en 0,3 s |
| Teclado y mouse del viewer durante el UAC | No llegan; un aviso en el registro en vez de cinco |
| Pantalla apagada, sin bloquear | Conecta, primer frame a los 1,4 s, y la pantalla queda encendida |

### Parte 2 (prototipo): agente como servicio de Windows
El escritorio seguro solo se abre a un proceso que corra como el sistema
(`LocalSystem`). La forma habitual de conseguirlo, y la que se propone:

1. **Un servicio** que arranca con el equipo, como `LocalSystem`. Mantiene el
   agente disponible antes de que nadie inicie sesión, que es lo que el acceso
   desatendido necesita de verdad.
2. **Un proceso de trabajo en la sesión del usuario.** Los servicios viven en
   la sesión 0, que no tiene pantalla; el servicio lanza el agente dentro de
   la sesión de consola con su propio testigo de sistema
   (`WTSGetActiveConsoleSessionId`, duplicar el testigo, fijarle la sesión,
   `CreateProcessAsUser`). Ese proceso hace lo mismo que el agente de hoy.
3. **Seguir al escritorio activo.** Cuando la sonda de la parte 1 detecta el
   cambio, los hilos de captura y de entrada se pasan al escritorio que recibe
   la entrada (`OpenInputDesktop` + `SetThreadDesktop`) y se vuelve a pedir la
   duplicación. Como sistema, eso ya no se niega.
4. **Ctrl+Alt+Supr desde el viewer** con `SendSAS`, que solo puede llamar un
   servicio y depende de una directiva del sistema (`SoftwareSASGeneration`).
5. **Cambios de sesión** (cerrar sesión, cambio rápido de usuario): el
   servicio los recibe y relanza el proceso de trabajo en la sesión nueva.
6. **Instalación y desinstalación** desde el propio ejecutable, con permisos
   de administrador. El modo actual, sin instalar nada, se conserva para el
   soporte asistido puntual, con la limitación de la parte 1 bien avisada.

Orden propuesto: 2 y 3 juntos primero (son los que resuelven UAC y el inicio de
sesión), después 1, 5 y 6, y al final 4.

### Lo que hay que decidir antes de implementarla
- **Cuánto código corre como sistema.** Resuelto: ver «Separación de
  privilegios».
- **Quién muestra el consentimiento.** En modo asistido el diálogo debe
  seguir saliendo en el escritorio del usuario, nunca en el seguro.
- **Firma del ejecutable.** Un servicio sin firmar que captura la pantalla es
  justo lo que los antivirus bloquean; enlaza con las actualizaciones
  firmadas de la hoja de ruta.

### Lo que hace el prototipo
`vv-agent --install-service --server … --id …` (como administrador, con
contraseña desatendida) y `vv-agent --uninstall-service`. Cubre los puntos 1, 2, 3 y 6, y el 5 mirando
cada segundo qué sesión está en la consola; falta el 4 (`SendSAS`).

- El ejecutable se copia a `Program Files`, donde solo escriben los
  administradores: un servicio de sistema en una carpeta editable regalaría el
  equipo a cualquier usuario. Las opciones y la contraseña van en un archivo
  que solo leen administradores y sistema, nunca en la línea de comandos.
- Sin consola, el indicador es un rótulo siempre encima en el escritorio del
  usuario. No se ve sobre el escritorio seguro.
- El rótulo lleva un botón «Terminar» para que quien está delante corte la
  sesión sin ser administrador. El viewer se despide y no vuelve solo, pero
  quien tenga la contraseña puede conectarse otra vez a mano: para impedirlo
  hay que parar el servicio.
- Solo acceso desatendido; el modo asistido sigue siendo sin instalar.

Comprobado en la VM: el viewer ve el UAC, lo acepta con su teclado y la orden
se ejecuta con nivel alto; el vídeo sigue al escritorio en los dos sentidos;
el rótulo aparece y desaparece con la sesión; portapapeles en ambos sentidos;
un usuario normal no puede leer la contraseña. Con el equipo bloqueado, una
sesión nueva conecta en 1,2 s, se ve la pantalla del PIN y se inicia sesión
escribiéndolo en `vv-viewer`. Si el agente muere, el servicio lo relanza en el
mismo segundo. «Terminar» acaba la sesión y la siguiente funciona. Instalar
encima de un servicio en marcha despide al viewer y lo actualiza (el
ejecutable sigue en uso un instante tras detenerse: se reintenta la copia).
Tras reiniciar el equipo el agente está disponible a los 29 s sin que nadie
inicie sesión; se entra con el PIN desde el viewer sin que la sesión se corte.
Desinstalar despide al viewer y borra el servicio y la contraseña (quedan el
ejecutable y los registros en `Program Files`).

### Separación de privilegios (2026-12-22)
El servicio mantiene una pareja de procesos y relanza los dos si uno termina:

| | Escritorio (`--service-host`) | Red (`--service-network`) |
|---|---|---|
| Hace | Captura, codificación, entrada, portapapeles y rótulo | Señalización, contraseña y WebRTC |
| Identidad | Sistema, en la sesión de la consola | `LocalService` sin privilegios, integridad baja, sin procesos hijos |
| Configuración | La lee del archivo protegido | Se la pasa el otro proceso |

- **El corte está después del codificador:** solo cruzan vídeo comprimido y
  órdenes, por dos tuberías anónimas que solo tienen ellos. Un frame sin
  comprimir por proceso habría tocado la ruta crítica de rendimiento.
- **El proceso del escritorio desconfía del otro:** mensajes con longitud
  máxima, y termina ante uno mal formado. Qué pantalla, códec y portapapeles
  se comparten lo decide su propia configuración.
- **El rótulo y «Terminar» están en el lado del escritorio:** el de red no
  puede ocultarlos, y al terminar la captura se corta sin esperarlo.
- **Se quitan los privilegios de `LocalService`** porque uno de ellos, el de
  suplantación, es un camino conocido hacia la cuenta de sistema.
- **Al arrancar, el proceso de red se comprueba a sí mismo** y se niega a
  funcionar si tiene más poder del previsto.
- En el motor, `vv_engine::desktop` es lo que una sesión necesita de la máquina
  y `vv_engine::split` lo sirve desde otro proceso. Sin servicio, todo sigue en
  un solo proceso.

**Qué no protege:** quien tome el proceso de red puede ver la pantalla y
teclear mientras dure, incluso responder a un UAC, porque ese es su trabajo; y
conoce la contraseña de acceso. Lo que pierde es el acceso directo al sistema,
y todo lo que haga se ve en pantalla con el rótulo puesto.

Comprobado en la VM: identidad y límites del proceso de red; vídeo,
portapapeles, UAC, «Terminar» y desinstalación por el canal. Matando
cualquiera de los dos, el viewer recupera la sesión solo en unos 3 s. El inicio
de sesión y el arranque con el equipo se probaron antes de separar. Al
desinstalar, el viewer no recibió la despedida y trató de reconectar;
corregido y cubierto por el escenario `split` del e2e, sin repetir en Windows.

## Alternativas descartadas como solución
- **Ejecutar el agente «como administrador»:** permite controlar ventanas
  elevadas, pero el escritorio seguro sigue negado.
- **Quitar el escritorio seguro del UAC** (directiva
  `PromptOnSecureDesktop`): el aviso saldría en el escritorio normal, a costa
  de bajar la seguridad de todo el equipo, y no arregla el inicio de sesión.
- **Manifiesto `uiAccess`:** exige ejecutable firmado e instalado en una ruta
  protegida, y tampoco da acceso al escritorio seguro.

## Sin verificar
- Del servicio: cambio rápido de usuario y cierre de sesión de Windows.
- Los casos con el equipo bloqueado y el agente sin instalar (parte 1). La cuenta de la VM es de
  Microsoft y desbloquearla exige a su dueño un código cada vez. El inicio de
  sesión usa el mismo mecanismo que el UAC, que sí se probó; la cortina con la
  pantalla apagada depende de que el toque de mouse la despierte también
  estando bloqueado.
- Dos caminos del código no llegaron a ejercitarse: la espera sin plazo del
  primer frame (en todas las pruebas llegó enseguida) y abrir el capturador
  con la duplicación negada (el vídeo ya espera antes de abrirlo).
- La parte 1 con la tubería GPU: la VM y el CI no tienen GPU con vídeo.
- Qué ocurre con una ventana elevada ya abierta (tras aceptar un UAC en el
  equipo): lo esperable es que se vea pero no acepte entrada del agente.
