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
