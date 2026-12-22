# Races in Postgres, on purpose

`charge` and `cancel` read the order, decide, and write. There is no sleep in
the service, so whether two requests meet in that window is a matter of luck.
`interleave` puts a proxy between the service and Postgres and decides which
request moves, one command at a time.

```bash
docker run -d --name pg-race -e POSTGRES_PASSWORD=postgres -p 127.0.0.1:55470:5432 postgres:16
cd examples/pg-race && npm install

anabasis run specs/double-charge.yaml                                 # exit 1
anabasis --config anabasis-fixed.yaml run specs                       # exit 0

docker rm -f pg-race
```

The failure says in which order the commands went:

```
'charged-once': 0.charges: expected 1, got 2; order of 'charge-twice': [1, 2, 2, 2, 2, 1, 1, 1]
```

Request 1 read the order, request 2 did everything, and request 1 went on with
what it had read. To repeat exactly that, replace the search in the spec:

```yaml
    interleave: { order: [1, 2, 2, 2, 2, 1, 1, 1] }
```

The same spec passes with `anabasis-fixed.yaml`: Postgres makes request 2 wait
for the row, and the order adapts to that.
