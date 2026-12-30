**Replay · Two charges of the same order leave one charge** (`double-charge`) → `Fail`

`run` · examples/pg-race

- run: Fail (cause: `product`) in 402 ms. 'charged-once': 0.charges: expected 1, got 2; order of 'charge-twice': \[1, 2, 2, 2, 2, 1, 1, 1\]

**run**

| # | | Step | Action | Check |
|--:|:-:|---|---|---|
| 0 | ✓ | services, env overrides, fake providers, and dead proxy | environment | api: dead proxy confirmed: http:​//127.0.0.1:9 |
| 0 | ✓ | one open order | fixture |  |
| 1 | ✓ | **charge-twice** | 2 concurrent requests | 2 concurrent responses: 201, 201; order \[1, 2, 2, 2, 2, 1, 1, 1\] |
| 2 | ✗ | **charged-once** | query → 1 row | 0.charges: expected 1, got 2 |

<details><summary>run · step 2 (mismatch): charged-once</summary>

0.charges: expected 1, got 2

Sent

```json
{
  "query": "SELECT count(*)::int AS charges FROM charges"
}
```

Received

```json
{
  "rows": [
    {
      "charges": 2
    }
  ]
}
```

</details>
<details><summary>run · step 1 (match): charge-twice</summary>

2 concurrent responses: 201, 201; order \[1, 2, 2, 2, 2, 1, 1, 1\]

Sent

```json
[
  {
    "body": null,
    "headers": {},
    "method": "POST",
    "path": "/charge",
    "persona": null,
    "provider": null,
    "service": "api"
  },
  {
    "body": null,
    "headers": {},
    "method": "POST",
    "path": "/charge",
    "persona": null,
    "provider": null,
    "service": "api"
  }
]
```

Received

```json
[
  {
    "body": {},
    "received_ms": 221,
    "sent_ms": 76,
    "status": 201
  },
  {
    "body": {},
    "received_ms": 208,
    "sent_ms": 85,
    "status": 201
  }
]
```

</details>
