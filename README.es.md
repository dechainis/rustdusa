# rustdusa

**La Store API de Medusa, servida desde Rust, una ruta a la vez.**

[English](README.md)

rustdusa es un experimento para pasar a Rust la parte más usada y de solo lectura de un backend
[Medusa v2](https://github.com/medusajs/medusa), sin hacer un fork de Medusa y sin romper la tienda.

Un servidor pequeño en Rust (la *puerta de entrada*) se pone delante de un Medusa sin modificar.
Las rutas de la Store API que ya están portadas las responde él; todo lo demás (carrito, checkout,
pagos, login, admin) pasa a Medusa sin cambios. Una ruta se activa solo cuando devuelve lo mismo que
Medusa sobre tráfico real grabado.

> **Estado: primera ruta portada.** `GET /store/product-categories` y `/store/product-categories/:id`
> se sirven desde Rust y coinciden con Medusa en todos los casos grabados (14/14). Lo demás sigue
> yendo a Medusa. Este README separa lo medido de lo planeado.

> rustdusa es un proyecto independiente, sin relación con Medusa ni sus mantenedores.

## Por qué

Medido en una tienda real con Medusa 2.23.1 (unos 700 productos, 23 categorías), en una misma
laptop, con los mismos datos, la misma petición y la misma carga (30 s, 20 conexiones), sin contar
Postgres:

**`GET /store/product-categories`** con los `fields` de la tienda y `limit=100`:

| | Medusa 2.23.1 (Node 26) | rustdusa | |
| --- | --- | --- | --- |
| Peticiones/s | 236 | **1,044** | ×4.4 |
| Latencia p50 / p99 | 84 / 112 ms | **18.6 / 27.8 ms** | ×4.5 / ×4.0 |
| Memoria pico con carga | 517 MB | **12 MB** | ×43 |
| CPU promedio | 109 % | 76 % | |

Mismas respuestas y ETags byte a byte; ninguna petición pasó a Medusa durante la prueba. El pico
de memoria de Medusa varió entre corridas (517 MB aquí, 792 MB en una anterior); el de rustdusa no.

**Antes de citar el ×43:** Medusa sigue corriendo al lado para todo lo que escribe, así que su
memoria en reposo no desaparece. Lo que ahorra una ruta portada es lo que Medusa gastaría
sirviéndola con carga, y la latencia de cada respuesta.

Cómo se midió y qué no dice: [docs/baseline.md](docs/baseline.md). Qué hace cada ruta, con las
rarezas de Medusa que se conservan a propósito: [docs/routes.md](docs/routes.md).

## Alcance

**Primero (lecturas, sin efectos):** ✅ `/store/product-categories`, `/store/products`, `/store/products/:id`,
`/store/collections`, `/store/regions`, `/store/currencies`.

**Se queda en Medusa:** carrito, checkout, pagos, pedidos, clientes y login, admin, workflows,
suscriptores, jobs y plugins.

## Cómo se porta una ruta

1. **Grabar** las respuestas reales del Medusa original con
   [rust-anything](https://github.com/erkamyaman/rust-anything), contra una copia desechable de la base.
2. **Portar** la ruta a Rust (axum + sqlx sobre el mismo esquema de Postgres), con montos en decimal exacto.
3. **Comprobar** que todos los casos grabados coinciden.
4. **Activar** la ruta en la puerta de entrada; lo demás sigue yendo a Medusa.

## Seguridad

Grabar ejecuta el Medusa real: hazlo sobre una **copia** de la base, con pagos y correos
desactivados, nunca en producción.

## Licencia

MIT.
