# rustdusa

**La Store API de Medusa, servida desde Rust, una ruta a la vez.**

[English](README.md)

rustdusa es un experimento para pasar a Rust la parte más usada y de solo lectura de un backend
[Medusa v2](https://github.com/medusajs/medusa), sin hacer un fork de Medusa y sin romper la tienda.

Un servidor pequeño en Rust (la *puerta de entrada*) se pone delante de un Medusa sin modificar.
Las rutas de la Store API que ya están portadas las responde él; todo lo demás (carrito, checkout,
pagos, login, admin) pasa a Medusa sin cambios. Una ruta se activa solo cuando devuelve lo mismo que
Medusa sobre tráfico real grabado.

> **Estado: 494 de los 497 endpoints de Medusa tienen ruta en Rust, cada uno responde los casos que
> entiende entero (lo demás se reenvía: todavía el 9,8 % de los casos grabados): casi toda la Store API (catálogo, cuentas, sesiones, el checkout
> con impuestos y promociones, órdenes con totales); las lecturas de la Admin API y sus escrituras
> de catálogo, inventario, clientes, precios, configuración, fulfillments, pagos y los casos simples
> de ediciones de órdenes, devoluciones, claims, cambios y edición de borradores (confirmar claims, cambios y ediciones todavía se reenvía). Un worker puede consumir el bus de
> eventos de Medusa (apagado por defecto). En producción Medusa necesita `@medusajs/locking-redis`
> y rustdusa `RUSTDUSA_LOCKING=redis` ([ADR-020](rust/DECISIONS.md)); el resto del backend está en el mapa [rust/MAP.md](rust/MAP.md).** Productos, categorías, colecciones,
> regiones, monedas, `/store/customers/me` y `/store/carts/:id` se sirven desde Rust y coinciden
> con Medusa: 2997/2997
> casos grabados en un Medusa limpio con rust-anything (respuestas, filas de la base y eventos),
> 101/101 lecturas con `fields` arbitrarios, cincuenta y seis escenarios de escritura, y en una tienda real
> 67/67 casos grabados y 814 pedidos más.
> Lo que Rust no entiende entero sigue yendo a Medusa. Este README separa
> lo medido de lo planeado.

> rustdusa es un proyecto independiente, sin relación con Medusa ni sus mantenedores.

## Por qué

Medido en una tienda real con Medusa 2.23.1 (unos 700 productos, 23 categorías), en una misma
laptop, con los mismos datos, la misma petición y la misma carga (30 s, 20 conexiones), sin contar
Postgres:

**`GET /store/products`**, la pestaña de inicio de la tienda (16 tarjetas de una categoría, con
precios):

| | Medusa 2.23.1 (Node 26) | rustdusa | |
| --- | --- | --- | --- |
| Peticiones/s | 55 | **155** | ×2.8 |
| Latencia p50 / p99 | 362 / 412 ms | **128 / 168 ms** | ×2.8 / ×2.5 |
| Memoria pico con carga | 805 MB | **41 MB** | ×20 |
| CPU promedio | 136 % | 74 % | |

Con las mismas 10 conexiones a Postgres que usa Medusa. rustdusa espera a Postgres, no a su CPU.
Este es el lector genérico, que acepta cualquier `fields`; una versión anterior de esta ruta,
escrita a mano, llegó a 188 peticiones/s con 24 MB.

**`GET /store/product-categories`** con los `fields` de la tienda y `limit=100`:

| | Medusa 2.23.1 (Node 26) | rustdusa | |
| --- | --- | --- | --- |
| Peticiones/s | 236 | **1,044** | ×4.4 |
| Latencia p50 / p99 | 84 / 112 ms | **18.6 / 27.8 ms** | ×4.5 / ×4.0 |
| Memoria pico con carga | 517 MB | **12 MB** | ×43 |
| CPU promedio | 109 % | 76 % | |

Mismas respuestas y ETags byte a byte; ninguna petición pasó a Medusa durante la prueba. El pico
de memoria de Medusa varió entre corridas (517 MB aquí, 792 MB en una anterior); el de rustdusa no.

**Antes de citar el ×20 o el ×43:** Medusa sigue corriendo al lado para todo lo que escribe, así que su
memoria en reposo no desaparece. Lo que ahorra una ruta portada es lo que Medusa gastaría
sirviéndola con carga, y la latencia de cada respuesta.

Cómo se midió y qué no dice: [docs/baseline.md](docs/baseline.md). Qué hace cada ruta, con las
rarezas de Medusa que se conservan a propósito: [docs/routes.md](docs/routes.md).

## Alcance

**Ya en Rust:** ✅ `/store/product-categories`, ✅ `/store/products` (con cualquier `fields`,
variantes con opciones e inventario), ✅ `/store/collections`, ✅ `/store/regions`,
✅ `/store/currencies`, ✅ `/store/product-tags`, ✅ `/store/product-types`,
✅ `/store/product-options`, ✅ `/store/customers/me` y sus direcciones, ✅ `/store/carts/:id`
(con totales en decimal exacto), ✅ `POST /store/carts` (carrito nuevo vacío) y
✅ `POST /store/carts/:id/line-items` (variante nueva en un carrito simple), ✅ `POST /store/carts/:id`
(email y metadata), ✅ cambiar y quitar ítems, publicando los eventos de Medusa en su bus de
Redis; ✅ `/store/products/:id`, ✅ variantes, ✅ motivos de devolución, ✅ opciones de envío
(precio plano), ✅ proveedores de pago, ✅ login, registro y renovación de token de clientes; ✅ sumar a un ítem existente y crear el
carrito con ítems, ✅ direcciones del carrito (sin tasas de impuesto todavía), ✅ métodos de
envío, ✅ cobro y sesión de pago con `pp_system_default`, ✅ crear la cuenta del cliente, su
perfil y sus direcciones.

**Todavía en Medusa:** impuestos con tasas, promociones, completar la orden, pedidos, sesiones, admin, workflows, suscriptores y
jobs. El plan ([rust/MAP.md](rust/MAP.md)) es portar todo el backend propio de Medusa, por
fases; el código propio de una tienda (sus rutas, suscriptores, su proveedor de pagos) no es
parte de rustdusa.

**Un lector en vez de 300 rutas.** Casi todas las rutas de Medusa hacen lo mismo: elegir campos,
cargar una entidad con sus relaciones y escribir JSON. `reference/` tiene un Medusa limpio que
vuelca su propio modelo de datos (126 entidades) y la configuración de sus rutas; `fields.rs`
porta la selección de campos de Medusa (probada con 510 casos generados por el código de Medusa)
y `graph.rs` lee cualquier entidad como lo hace el ORM de Medusa y escribe sus claves en su orden.

## Cómo se porta una ruta

1. **Grabar** las respuestas reales del Medusa original con
   [rust-anything](https://github.com/erkamyaman/rust-anything), contra una copia desechable de la base.
2. **Portar** la ruta a Rust (axum + sqlx sobre el mismo esquema de Postgres). No se calcula ningún
   monto: los precios se copian de Postgres y se escriben como los escribe Medusa.
3. **Comprobar** que todos los casos grabados coinciden.
4. **Activar** la ruta en la puerta de entrada; lo demás sigue yendo a Medusa.

## Lo que deja de ver Medusa

Una petición que responde Rust nunca pasa por los middlewares de Medusa: si tu Medusa cuenta
peticiones, las registra o agrega cabeceras en un middleware propio, no verá las portadas.

## Seguridad

Grabar ejecuta el Medusa real: hazlo sobre una **copia** de la base, con pagos y correos
desactivados, nunca en producción.

## Licencia

MIT.
