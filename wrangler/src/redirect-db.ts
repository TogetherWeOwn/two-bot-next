// One Client per request: Hyperdrive owns the pool, and a Worker I/O object
// must not outlive the request that created it.
// https://developers.cloudflare.com/hyperdrive/examples/connect-to-postgres/postgres-drivers-and-libraries/node-postgres/
import { Client } from "pg";
import { DB_TIMEOUT_MS, type ConnectFn } from "./redirect-store.ts";

export const connectPostgres: ConnectFn = async (connectionString) => {
  const client = new Client({
    connectionString,
    connectionTimeoutMillis: DB_TIMEOUT_MS,
    query_timeout: DB_TIMEOUT_MS,
  });
  client.on("error", () => undefined);
  try {
    await client.connect();
  } catch (err) {
    client.end().catch(() => undefined);
    throw err;
  }
  return client;
};
