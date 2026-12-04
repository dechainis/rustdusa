# rustdusa

**La Store API de Medusa, servida desde Rust, una ruta a la vez.**

[English](README.md)

rustdusa es un experimento para pasar a Rust la parte más usada y de solo lectura de un backend
[Medusa v2](https://github.com/medusajs/medusa), sin hacer un fork de Medusa y sin romper la tienda.

Un servidor pequeño en Rust (la *puerta de entrada*) se pone delante de un Medusa sin modificar.
Las rutas de la Store API que ya están portadas las responde él; todo lo demás (carrito, checkout,
pagos, login, admin) pasa a Medusa sin cambios. Una ruta se activa solo cuando devuelve lo mismo que
Medusa sobre tráfico real grabado.

> **Estado: día uno.** El servidor Rust solo responde `/health`. Todavía no hay rutas de Medusa
> portadas. Este README separa lo medido de lo planeado.

> rustdusa es un proyecto independiente, sin relación con Medusa ni sus mantenedores.

## Por qué

En un servidor chico, la memoria de Node suele acabarse antes que la CPU. Medido en una tienda real
con Medusa 2.23.1 (unos 700 productos), en una laptop:

| | Medusa 2.23.1 (Node 26) |
| --- | --- |
| Memoria en reposo | **410 MB** RSS |
| Memoria pico con carga | **763 MB** RSS |
| `GET /store/products?limit=12`, 20 conexiones, 30 s | 403 req/s, p50 49 ms, p99 66 ms |
| CPU con esa carga | ~1.15 núcleos (un proceso de Node) |

Cómo se midió y qué no dice: [docs/baseline.md](docs/baseline.md).

La meta es servir el catálogo desde Rust con una fracción de esa memoria y usando todos los núcleos
en un solo proceso, mientras Medusa sigue haciendo todo lo que escribe. Las cifras de Rust entran a
la tabla solo cuando una ruta portada pase sus comprobaciones y se mida con los mismos datos y la
misma máquina.

## Alcance

**Primero (lecturas, sin efectos):** `GET /store/products`, `/store/products/:id`,
`/store/product-categories`, `/store/collections`, `/store/regions`, `/store/currencies`.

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
