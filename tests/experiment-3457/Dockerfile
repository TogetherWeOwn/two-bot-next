# The box: Postgres plus PgBouncer. Both versions use this image, and only one starts PgBouncer.
FROM postgres:18.7
RUN apt-get update && apt-get install -y --no-install-recommends pgbouncer && rm -rf /var/lib/apt/lists/*
COPY pgbouncer.ini /etc/pgbouncer/experiment.ini
