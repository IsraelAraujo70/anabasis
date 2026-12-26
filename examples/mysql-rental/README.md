# An old MySQL database, and two services on it

A shop that rents tools, on a schema that was made long ago ([`schema.sql`](schema.sql)): `latin1`
beside `utf8mb4`, `0000-00-00` for "never", `INT(1)` for yes and no, money in `DECIMAL`, and a MyISAM
table without a primary key. [`legacy/server.mjs`](legacy/server.mjs) is the old service, and
[`rewrite/server.mjs`](rewrite/server.mjs) the one that takes its place. The same specs run on both.

```bash
docker run -d --name mysql-rental -e MYSQL_ROOT_PASSWORD=verify-root -p 127.0.0.1:55480:3306 \
  --tmpfs /var/lib/mysql mysql:8.0 --skip-log-bin --innodb-flush-log-at-trx-commit=0   # or mysql:5.7
cd examples/mysql-rental && npm install

anabasis --config legacy.yaml run specs --out report/legacy          # exit 0
anabasis --config rewrite.yaml run specs --out report/rewrite        # exit 0

docker rm -f mysql-rental
```

Every spec starts with a copy of a clean database, which `lifecycle.template` makes once from
`schema.sql`. The first rental always has the id 1000.

**A cent that is lost.** `DEFECT=cents` makes the rewrite do the sums with floating point numbers:

```bash
DEFECT=cents anabasis --config rewrite.yaml run specs                # exit 1
```

```
'rent for three days': total: expected "3.45", got "3.42"
```

**Two people and one tool.** The [flow file](flows/rental.ts) reads the tables, and sends two requests
at the same moment. In MySQL nothing orders their commands, so a race shows up by chance, and
`--tries` gives it more of them:

```bash
anabasis --config rewrite.yaml run flows/rental.ts --tries 5         # exit 0
```

The rewrite locks the row of the tool. The old service does not, and may rent it twice.
