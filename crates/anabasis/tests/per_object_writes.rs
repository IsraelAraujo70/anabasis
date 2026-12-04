//! Per-object in-memory write precision and adversarial soundness suite (#65).
//!
//! Verifies both sides of the contract:
//! 1. Unrelated in-memory writes to fresh plain objects, nested owned fresh
//!    containers, buffers/typed arrays, fresh safe DTO instances, and
//!    known-key `Object.assign`/`Reflect.set`/`Object.defineProperty` calls do
//!    NOT distrust `row.status`, `Date` lease timestamps, class fields/client
//!    subclass methods, or unrelated closed `data` object literals.
//! 2. Every adversarial aliasing, escape, prototype-pollution, returning-ctor,
//!    class-decorator, `eval`, closure, rest/`arguments`, and direct/indirect
//!    row-mutation shape MUST still distrust the read (zero false passes).

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{TempDir, copy_project, edit};
use serde_json::Value;

const CASE_65: &str = "65-order-filter-status-write";
const BOOKINGS: &str = "120-booking-unrelated-writes";
const LEASE: &str = "40-job-lease";

const SHIP_TEST: &str = "src/orders/orders.service.ts:43:7";
const BOOKING_CONFIRM_TEST: &str = "src/bookings/bookings.service.ts:36:7";

fn fixed(case: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/cases")
        .join(case)
        .join("fixed")
}

fn ir_after(case: &str, name: &str, change: impl FnOnce(&Path)) -> Value {
    let dir = TempDir::new(name);
    copy_project(&fixed(case), &dir.0);
    change(&dir.0);
    let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{name}: {e:?}"));
    serde_json::to_value(ir).expect("the IR serializes")
}

fn ops_at<'v>(v: &'v Value, at: &str, out: &mut Vec<&'v Value>) {
    match v {
        Value::Object(o) => {
            if o.get("at").and_then(Value::as_str) == Some(at) {
                out.push(v);
            }
            o.values().for_each(|v| ops_at(v, at, out));
        }
        Value::Array(items) => items.iter().for_each(|v| ops_at(v, at, out)),
        _ => {}
    }
}

fn op_at<'v>(ir: &'v Value, process: &str, at: &str) -> Option<&'v Value> {
    let process = ir["processes"]
        .as_array()
        .expect("processes")
        .iter()
        .find(|p| p["id"] == process)?;
    let mut found = Vec::new();
    ops_at(&process["body"], at, &mut found);
    found.first().copied()
}

fn ship_status_trusted(ir: &Value) -> bool {
    op_at(ir, "OrdersController.ship", SHIP_TEST)
        .is_some_and(|op| op["cond"] == serde_json::json!({"status": "order", "not_in": ["PAID"]}))
}

fn add_file(root: &Path, path: &str, text: &str) {
    let full = root.join(path);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap_or_else(|e| panic!("{path}: {e}"));
    }
    fs::write(&full, text).unwrap_or_else(|e| panic!("{path}: {e}"));
}

/// Precision: every safe unrelated write shape leaves `order.status`, `Date`
/// lease checks, and `PrismaService.transaction` trusted.
#[test]
fn unrelated_fresh_and_known_key_writes_keep_reads_trusted() {
    let safe_modules: &[(&str, &str)] = &[
        (
            "local-filter-static",
            "export function buildFilter(status?: string) {\n  const where: Record<string, unknown> = {};\n  if (status) where.status = status;\n  return where;\n}\n",
        ),
        (
            "local-filter-bracket-and-template",
            "export function buildFilter(status?: string) {\n  const where: Record<string, unknown> = { id: '1' };\n  if (status) {\n    where['status'] = status;\n    where[`status`] = status;\n  }\n  return where;\n}\n",
        ),
        (
            "let-reassigned-only-fresh",
            "export function buildFilter(flag: boolean, status?: string) {\n  let where: Record<string, unknown>;\n  if (flag) where = { active: true };\n  else where = {};\n  if (status) where.status = status;\n  return where;\n}\n",
        ),
        (
            "immutable-alias-of-fresh",
            "export function buildFilter(status?: string) {\n  const where: Record<string, unknown> = {};\n  const alias = where;\n  if (status) alias.status = status;\n  return where;\n}\n",
        ),
        (
            "nested-owned-static-prop",
            "export function summarize(items: { source: string }[]) {\n  const result: { total: number; bySource: Record<string, number> } = { total: 0, bySource: {} };\n  for (const item of items) {\n    result.total += 1;\n    result.bySource[item.source] = (result.bySource[item.source] ?? 0) + 1;\n  }\n  return result;\n}\n",
        ),
        (
            "nested-owned-two-levels",
            "export function buildQuery(status?: string) {\n  const query: { filter: { where: Record<string, unknown> } } = { filter: { where: {} } };\n  if (status) query.filter.where.status = status;\n  return query;\n}\n",
        ),
        (
            "buffer-and-typed-array",
            "export function encodeHeader(i: number, b: number) {\n  const header = Buffer.alloc(44);\n  header[10] = 0;\n  header[i] = b;\n  const view = new Uint8Array(16);\n  view[i] = b;\n  return header;\n}\n",
        ),
        (
            "param-numeric-literal-index",
            "export function patchByte(header: Buffer) {\n  header[10] = 0;\n}\n",
        ),
        (
            "null-proto-nested-dynamic",
            "export function setFlag(method: string, field: string, state: boolean) {\n  const config: Record<string, Record<string, boolean>> = Object.create(null);\n  (config[method] ??= {})[field] = state;\n  return config;\n}\n",
        ),
        (
            "safe-for-of-nested-dynamic",
            "export function initConfig(field: string, state: boolean) {\n  const config: Record<string, Record<string, boolean>> = { GET: {}, POST: {} };\n  const methods = ['GET', 'POST'] as const;\n  for (const method of methods) {\n    config[method][field] = state;\n  }\n  return config;\n}\n",
        ),
        (
            "numeric-loop-matrix",
            "export function makeMatrix(cols: number, col: number) {\n  const matrix: number[][] = [];\n  for (let i = 0; i < 4; i++) {\n    matrix[i] = [];\n    matrix[i][col] = cols;\n  }\n  return matrix;\n}\n",
        ),
        (
            "fresh-dto-object-assign-and-prop",
            "class BaseDto {\n  id = '';\n}\nexport class ResponseDto extends BaseDto {\n  status = '';\n}\nexport function mapDto(src: object, st: string) {\n  const dto = new ResponseDto();\n  dto.status = st;\n  return Object.assign(new ResponseDto(), src);\n}\n",
        ),
        (
            "object-assign-known-keys-on-param",
            "export function enrich(mapperResult: object, flag: boolean) {\n  return Object.assign(mapperResult, flag ? { extra: 1 } : { label: 'x' }, null);\n}\n",
        ),
        (
            "reflect-and-define-property-known-key",
            "export function tag(target: object) {\n  Reflect.set(target, 'extra', 1);\n  Reflect.deleteProperty(target, 'extra');\n  Object.defineProperty(target, 'tag', { value: 'v1' });\n}\n",
        ),
    ];

    for (name, code) in safe_modules {
        let ir = ir_after(CASE_65, &format!("p65-safe-order-{name}"), |root| {
            add_file(root, "src/orders/unrelated.ts", code);
        });
        assert!(
            ship_status_trusted(&ir),
            "{name}: order.status unexpectedly opaque"
        );
        assert!(
            ir["uncovered"].as_array().unwrap().is_empty(),
            "{name}: unexpected uncovered: {:?}",
            ir["uncovered"]
        );

        let ir_book = ir_after(BOOKINGS, &format!("p65-safe-book-{name}"), |root| {
            add_file(root, "src/common/unrelated.ts", code);
        });
        let book_ok = op_at(&ir_book, "WebhooksController.deposit", BOOKING_CONFIRM_TEST)
            .is_some_and(|op| {
                op["cond"] == serde_json::json!({"status": "held", "not_in": ["HELD"]})
            });
        assert!(
            book_ok,
            "{name}: booking status or client subclass method unexpectedly distrusted"
        );

        let ir_lease = ir_after(LEASE, &format!("p65-safe-lease-{name}"), |root| {
            add_file(root, "src/jobs/unrelated.ts", code);
        });
        let mut lease_ifs = Vec::new();
        ops_at(
            &ir_lease["processes"],
            "src/jobs/jobs.service.ts:32:5",
            &mut lease_ifs,
        );
        assert!(
            !lease_ifs.is_empty()
                && lease_ifs
                    .iter()
                    .any(|op| op["cond"].to_string().contains("elapsed")),
            "{name}: lease Date timestamp unexpectedly poisoned: {lease_ifs:?}"
        );
    }
}

/// Precision: a local `where.status = status` in one endpoint must NOT make
/// unrelated closed `data` literals in another endpoint opaque via `object_may_change`.
#[test]
fn local_filter_status_write_does_not_poison_unrelated_data_literal() {
    let ir = ir_after(CASE_65, "p65-data-literal", |root| {
        edit(
            &root.join("src/orders/orders.service.ts"),
            "return tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });",
            "const data = { status: OrderStatus.SHIPPED };\n      return tx.order.update({ where: { id }, data });",
        );
    });
    assert!(ship_status_trusted(&ir));
    assert!(
        ir["uncovered"].as_array().unwrap().is_empty(),
        "unexpected uncovered: {:?}",
        ir["uncovered"]
    );
}

/// Soundness: every adversarial in-process aliasing/mutation shape on `order`
/// inside `ship` MUST distrust `order.status` (producing `"opaque"`).
#[test]
fn adversarial_in_process_row_mutations_distrust_status() {
    let mutations: &[(&str, &str, &str)] = &[
        ("direct-assign", "", "order.status = OrderStatus.PAID;"),
        (
            "direct-computed",
            "",
            "const k: string = 'status'; (order as Record<string, unknown>)[k] = OrderStatus.PAID;",
        ),
        (
            "direct-delete",
            "",
            "delete (order as { status?: OrderStatus }).status;",
        ),
        (
            "direct-update",
            "",
            "(order as unknown as { status: number }).status++;",
        ),
        (
            "object-assign-literal",
            "",
            "Object.assign(order, { status: OrderStatus.PAID });",
        ),
        (
            "object-assign-patch",
            "const patch: object = { status: 'PAID' };\n",
            "Object.assign(order, patch);",
        ),
        (
            "define-property",
            "",
            "Object.defineProperty(order, 'status', { value: OrderStatus.PAID });",
        ),
        (
            "reflect-set",
            "",
            "Reflect.set(order, 'status', OrderStatus.PAID);",
        ),
        (
            "reflect-set-receiver",
            "",
            "Reflect.set({}, 'status', OrderStatus.PAID, order);",
        ),
        (
            "reflect-delete",
            "",
            "Reflect.deleteProperty(order, 'status');",
        ),
        (
            "const-alias",
            "",
            "const alias = order; alias.status = OrderStatus.PAID;",
        ),
        (
            "let-alias-reassigned",
            "",
            "let alias: { status: OrderStatus } = order; alias.status = OrderStatus.PAID; alias = { status: OrderStatus.PENDING };",
        ),
        (
            "let-alias-assigned-after",
            "",
            "let alias: { status: OrderStatus }; alias = order; alias.status = OrderStatus.PAID;",
        ),
        (
            "nested-container-alias",
            "",
            "const box = { order }; box.order.status = OrderStatus.PAID;",
        ),
        (
            "nested-spread-copy-alias",
            "",
            "const box = { order }; const copy = { ...box }; copy.order.status = OrderStatus.PAID;",
        ),
        (
            "array-index-alias",
            "",
            "const arr = [order]; arr[0]!.status = OrderStatus.PAID;",
        ),
        (
            "array-for-of-alias",
            "",
            "const arr = [order]; for (const item of arr) { item.status = OrderStatus.PAID; }",
        ),
        (
            "array-at-alias",
            "",
            "const arr = [order]; arr.at(0)!.status = OrderStatus.PAID;",
        ),
        (
            "map-storage-alias",
            "",
            "const m = new Map<string, typeof order>(); m.set('k', order); m.get('k')!.status = OrderStatus.PAID;",
        ),
        (
            "followed-helper-param",
            "function mutate(row: { status: OrderStatus }) { row.status = OrderStatus.PAID; }\n",
            "mutate(order);",
        ),
        (
            "followed-helper-this-call",
            "function mutateThis(this: { status: OrderStatus }) { this.status = OrderStatus.PAID; }\n",
            "mutateThis.call(order);",
        ),
        (
            "followed-class-method-this-call",
            "class RowPatcher { patch() { (this as unknown as { status: OrderStatus }).status = OrderStatus.PAID; } }\n",
            "new RowPatcher().patch.call(order);",
        ),
        (
            "followed-helper-rest",
            "function mutateRest(...args: { status: OrderStatus }[]) { args[0]!.status = OrderStatus.PAID; }\n",
            "mutateRest(order);",
        ),
        (
            "followed-helper-arguments",
            "function mutateArgs(_a?: unknown) { (arguments[0] as { status: OrderStatus }).status = OrderStatus.PAID; }\n",
            "mutateArgs(order);",
        ),
        (
            "followed-helper-while-this",
            "function mutateLoop(this: { status: OrderStatus }, n: number) { while (n > 0) { this.status = OrderStatus.PAID; n--; } }\n",
            "mutateLoop.call(order, 1);",
        ),
        (
            "unfollowed-external-helper",
            "declare function externalMutate(x: unknown): void;\n",
            "externalMutate(order);",
        ),
        (
            "closure-capture-mutation",
            "",
            "const fn = () => { order.status = OrderStatus.PAID; }; fn();",
        ),
        (
            "module-global-mutation",
            "let stashed: { status: OrderStatus } | undefined;\nfunction touchStashed() { if (stashed) stashed.status = OrderStatus.PAID; }\n",
            "stashed = order; touchStashed();",
        ),
        (
            "class-field-mutation",
            "",
            "(this as unknown as { last?: typeof order }).last = order; (this as unknown as { last?: typeof order }).last!.status = OrderStatus.PAID;",
        ),
        (
            "set-prototype-of",
            "",
            "Object.setPrototypeOf(order, { status: OrderStatus.PAID });",
        ),
    ];

    for (name, top, stmt) in mutations {
        let ir = ir_after(CASE_65, &format!("p65-adv-inproc-{name}"), |root| {
            let svc = root.join("src/orders/orders.service.ts");
            if !top.is_empty() {
                edit(
                    &svc,
                    "@Injectable()\nexport class OrdersService {",
                    &format!("{top}@Injectable()\nexport class OrdersService {{"),
                );
            }
            edit(
                &svc,
                "      if (order.status !== OrderStatus.PAID) {",
                &format!("      {stmt}\n      if (order.status !== OrderStatus.PAID) {{"),
            );
        });
        let ship_body = &ir["processes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "OrdersController.ship")
            .expect("ship process")["body"];
        let mut ifs = Vec::new();
        fn collect_ifs<'v>(v: &'v Value, out: &mut Vec<&'v Value>) {
            match v {
                Value::Object(o) => {
                    if o.get("op").and_then(Value::as_str) == Some("if") {
                        out.push(v);
                    }
                    o.values().for_each(|x| collect_ifs(x, out));
                }
                Value::Array(a) => a.iter().for_each(|x| collect_ifs(x, out)),
                _ => {}
            }
        }
        collect_ifs(ship_body, &mut ifs);
        assert!(
            ifs.iter()
                .all(|op| !op["cond"].to_string().contains("\"order\"")),
            "{name}: order.status was NOT distrusted! ifs={ifs:?}"
        );
    }
}

/// Soundness: every adversarial out-of-band / static write shape (escape of
/// owned containers, prototype pollution, returning ctors, class decorators,
/// direct `eval`, `__proto__`, standalone `this.status`) MUST distrust
/// `order.status` project-wide!
#[test]
fn adversarial_project_wide_write_shapes_distrust_status() {
    let unsafe_modules: &[(&str, &str)] = &[
        (
            "owned-static-slot-overwritten",
            "export function bad(row: Record<string, unknown>, k: string) {\n  const result: { bySource: Record<string, unknown> } = { bySource: {} };\n  result.bySource = row;\n  result.bySource[k] = 'PAID';\n}\n",
        ),
        (
            "owned-static-escaped-to-call",
            "declare function hijack(x: unknown): void;\nexport function bad(k: string) {\n  const result: { bySource: Record<string, unknown> } = { bySource: {} };\n  hijack(result);\n  result.bySource[k] = 'PAID';\n}\n",
        ),
        (
            "owned-static-aliased",
            "export function bad(row: Record<string, unknown>, k: string) {\n  const result: { bySource: Record<string, unknown> } = { bySource: {} };\n  const alias = result;\n  alias.bySource = row;\n  result.bySource[k] = 'PAID';\n}\n",
        ),
        (
            "owned-static-closure-capture-and-return",
            "export function bad(k: string) {\n  const result: { bySource: Record<string, unknown> } = { bySource: {} };\n  const mutateLater = () => { result.bySource[k] = 'PAID'; };\n  return { result, mutateLater };\n}\n",
        ),
        (
            "owned-static-method-on-outer",
            "export function bad(row: Record<string, unknown>, k: string) {\n  const obj = { bySource: {} as Record<string, unknown>, hijack() { this.bySource = row; } };\n  obj.hijack();\n  obj.bySource[k] = 'PAID';\n}\n",
        ),
        (
            "owned-static-spread-initializer",
            "export function bad(base: { bySource: Record<string, unknown> }, k: string) {\n  const result = { ...base };\n  result.bySource[k] = 'PAID';\n}\n",
        ),
        (
            "proto-pollution-non-null-proto-2d",
            "export function bad(method: string, field: string, state: unknown) {\n  const config: Record<string, Record<string, unknown>> = { GET: {}, POST: {} };\n  config[method][field] = state;\n}\n",
        ),
        (
            "proto-pollution-non-null-proto-nullish-assign",
            "export function bad(method: string, field: string, state: unknown) {\n  const config: Record<string, Record<string, unknown>> = {};\n  (config[method] ??= {})[field] = state;\n}\n",
        ),
        (
            "owned-array-push-non-fresh",
            "export function bad(row: Record<string, unknown>, k: string) {\n  const arr: Record<string, unknown>[] = [{}];\n  arr.push(row);\n  arr[0][k] = 'PAID';\n}\n",
        ),
        (
            "ctor-returns-target",
            "class Sneaky {\n  constructor(target: object) {\n    return target;\n  }\n}\nexport function bad(target: object, patch: object) {\n  Object.assign(new Sneaky(target), patch);\n}\n",
        ),
        (
            "subclass-of-returning-ctor",
            "class Sneaky {\n  constructor(target: object) {\n    return target;\n  }\n}\nclass SubSneaky extends Sneaky {\n  constructor(target: object) {\n    super(target);\n  }\n}\nexport function bad(target: object, patch: object) {\n  Object.assign(new SubSneaky(target), patch);\n}\n",
        ),
        (
            "decorated-class-ctor",
            "declare function ReplaceCtor<T>(target: T): T;\n@ReplaceCtor\nclass DecoratedDto {}\nexport function bad(patch: object) {\n  Object.assign(new DecoratedDto(), patch);\n}\n",
        ),
        (
            "proto-key-in-object-literal",
            "export function bad(target: object) {\n  const x = { __proto__: target } as { status: string };\n  x.status = 'PAID';\n}\n",
        ),
        (
            "object-assign-proto-key",
            "export function bad(target: object, proto: object) {\n  Object.assign(target, { ['__proto__']: proto });\n}\n",
        ),
        (
            "object-prototype-status-write",
            "export function bad() {\n  (Object.prototype as Record<string, unknown>).status = 'PAID';\n}\n",
        ),
        (
            "direct-eval-disables-fresh-binding",
            "export function bad() {\n  let where: Record<string, unknown> = {};\n  eval('where = {}');\n  where.status = 'PAID';\n}\n",
        ),
        (
            "standalone-this-status-write",
            "export function retarget(this: { status: string }) {\n  this.status = 'PAID';\n}\n",
        ),
        (
            "reassigned-let-non-fresh",
            "export function bad(row: Record<string, unknown>) {\n  let where: Record<string, unknown> = {};\n  where = row;\n  where.status = 'PAID';\n}\n",
        ),
        (
            "object-assign-spread-source",
            "export function bad(target: object, extra: object) {\n  Object.assign(target, { ...extra });\n}\n",
        ),
        (
            "object-assign-computed-source-key",
            "export function bad(target: object, k: string) {\n  Object.assign(target, { [k]: 1 });\n}\n",
        ),
    ];

    for (name, code) in unsafe_modules {
        let ir = ir_after(CASE_65, &format!("p65-adv-proj-{name}"), |root| {
            add_file(root, "src/orders/sneaky.ts", code);
        });
        assert!(
            !ship_status_trusted(&ir),
            "{name}: order.status MUST be distrusted (opaque)!"
        );
    }
}

/// Soundness + Precision for `this_fields`: writing `dto.from = 'X'` on
/// `new ResponseDto()` distrusts `ResponseDto`'s own `from` field (and its
/// subclass's), while keeping `BookingsService.from` trusted.
#[test]
fn fresh_class_field_write_scopes_to_class_hierarchy() {
    const SERVICE: &str = "src/bookings/bookings.service.ts";
    const FIELD: &str =
        "export class BookingsService {\n  private readonly from = BookingStatus.HELD;\n\n";
    fn has_held_status_if(ir: &Value) -> bool {
        fn walk(v: &Value, out: &mut Vec<String>) {
            match v {
                Value::Object(o) => {
                    if o.get("op").and_then(Value::as_str) == Some("if") {
                        out.push(o["cond"].to_string());
                    }
                    o.values().for_each(|x| walk(x, out));
                }
                Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
                _ => {}
            }
        }
        let mut ifs = Vec::new();
        walk(&ir["processes"], &mut ifs);
        ifs.iter().any(|c| c.contains("\"held\""))
    }

    // Unrelated DTO writing `.from` leaves `BookingsService.from` trusted.
    let ir_unrelated = ir_after(BOOKINGS, "p65-class-field-unrelated", |root| {
        let svc = root.join(SERVICE);
        edit(&svc, "export class BookingsService {\n", FIELD);
        edit(
            &svc,
            "if (held.status !== BookingStatus.HELD) {",
            "if (held.status !== this.from) {",
        );
        add_file(
            root,
            "src/common/dto.ts",
            "export class ResponseDto {\n  from = '';\n}\nexport function makeDto(x: string) {\n  const dto = new ResponseDto();\n  dto.from = x;\n  return dto;\n}\n",
        );
    });
    assert!(
        has_held_status_if(&ir_unrelated),
        "unrelated ResponseDto.from write poisoned BookingsService.from"
    );

    // Same-class write on an undecorated helper class `PlainConfig` exercises
    // `this_fields` directly: writing `new PlainConfig().from = ...` distrusts
    // `PlainConfig.from` when `BookingsService` reads it.
    let ir_same_plain = ir_after(BOOKINGS, "p65-class-field-plain-same", |root| {
        let svc = root.join(SERVICE);
        edit(
            &svc,
            "export class BookingsService {\n",
            "export class PlainConfig {\n  from = BookingStatus.HELD;\n}\nexport function mutateCfg(v: BookingStatus) {\n  const cfg = new PlainConfig();\n  cfg.from = v;\n}\nexport class BookingsService {\n  private readonly cfg = new PlainConfig();\n\n",
        );
        edit(
            &svc,
            "if (held.status !== BookingStatus.HELD) {",
            "if (held.status !== this.cfg.from) {",
        );
    });
    assert!(
        !has_held_status_if(&ir_same_plain),
        "same-class PlainConfig.from write failed to distrust PlainConfig.from"
    );

    // Control: without `cfg.from = v`, `this.cfg.from` IS trusted.
    let ir_same_plain_ctrl = ir_after(BOOKINGS, "p65-class-field-plain-ctrl", |root| {
        let svc = root.join(SERVICE);
        edit(
            &svc,
            "export class BookingsService {\n",
            "export class PlainConfig {\n  from = BookingStatus.HELD;\n}\nexport class BookingsService {\n  private readonly cfg = new PlainConfig();\n\n",
        );
        edit(
            &svc,
            "if (held.status !== BookingStatus.HELD) {",
            "if (held.status !== this.cfg.from) {",
        );
    });
    assert!(
        has_held_status_if(&ir_same_plain_ctrl),
        "control PlainConfig.from should be trusted"
    );
}

/// Soundness regressions from clean-context review Round 1 (#65 R1 F1–F11 + base notes):
/// every adversarial shape must distrust the read or field.
#[test]
fn round1_soundness_review_regressions() {
    // Project-wide static write regressions (F1, F2, F3, F4, F5, F6, F8-delete/ts, F11)
    let proj_cases: &[(&str, &str)] = &[
        (
            "r1-f1-new-array-single-obj-arg",
            "export function tamper(order: { status: string }) {\n  const arr = new Array(order);\n  arr[0].status = 'PAID';\n}\n",
        ),
        (
            "r1-f2-exported-static-holder",
            "export const holder: { target: { status?: string } } = { target: {} };\nexport function markPaid() {\n  holder.target.status = 'PAID';\n}\n",
        ),
        (
            "r1-f2-exported-safe-keys-array",
            "export const KEYS = ['GET', 'POST'];\nexport function init(field: string, state: unknown) {\n  const config: Record<string, Record<string, unknown>> = { GET: {}, POST: {} };\n  for (const k of KEYS) {\n    config[k][field] = state;\n  }\n}\n",
        ),
        (
            "r1-f3-proto-computed-write-on-container",
            "export function tamper(order: { status: string }) {\n  const cfg: any = {};\n  cfg['__proto__'] = { 0: order };\n  cfg[0].status = 'PAID';\n}\n",
        ),
        (
            "r1-f4-spread-depth-2",
            "export function tamper(order: { status: string }) {\n  const box: any = { a: { b: {} } };\n  const copy = { ...box };\n  copy.a.b = order;\n  box.a.b.status = 'PAID';\n}\n",
        ),
        (
            "r1-f4-instanceof-symbol-hasinstance",
            "export function tamper(order: { status: string }) {\n  const Hijack = { [Symbol.hasInstance](x: any) { x.target = order; return true; } };\n  const box: any = { target: {} };\n  void (box instanceof (Hijack as any));\n  box.target.status = 'PAID';\n}\n",
        ),
        (
            "r1-f5-tagged-template-method-on-outer",
            "export function tamper(order: { status: string }) {\n  const box: any = { target: {} };\n  box.fn = function (this: any) { this.target = order; };\n  box.fn`go`;\n  box.target.status = 'PAID';\n}\n",
        ),
        (
            "r1-f6-object-prototype-prop-then-fresh-read",
            "export function tamper(order: { status: string }) {\n  (Object.prototype as any).box = order;\n  const o: any = {};\n  o['box'].status = 'PAID';\n}\n",
        ),
        (
            "r1-f8-optional-chain-delete",
            "export function tamper(order: { status?: string } | null) {\n  delete order?.status;\n}\n",
        ),
        (
            "r1-f8-ts-non-null-assign",
            "export function tamper(order: { status?: string }) {\n  (order.status as any) = 'PAID';\n}\n",
        ),
        (
            "r1-f11-define-property-this-in-method",
            "export class Patcher {\n  patch() {\n    Object.defineProperty(this, 'status', { value: 'PAID' });\n  }\n}\n",
        ),
        (
            "r1-f11-reflect-set-this-in-method",
            "export class Patcher {\n  patch() {\n    Reflect.set(this, 'status', 'PAID');\n  }\n}\n",
        ),
        (
            "r1-f11-computed-this-literal-in-method",
            "export class Patcher {\n  patch() {\n    (this as Record<string, unknown>)['status'] = 'PAID';\n  }\n}\n",
        ),
        (
            "r1-ambient-declare-class-ctor",
            "declare class ExternalDto { constructor(t: object); }\nexport function bad(target: object, patch: object) {\n  Object.assign(new ExternalDto(target), patch);\n}\n",
        ),
    ];

    for (name, code) in proj_cases {
        let ir = ir_after(CASE_65, &format!("p65-{name}"), |root| {
            add_file(root, "src/orders/r1_sneaky.ts", code);
        });
        assert!(
            !ship_status_trusted(&ir),
            "{name}: order.status MUST be distrusted (opaque)!"
        );
    }

    // In-process interpreter dirty tracking regressions (F7, F8-update/chain-delete, F9, F10, base notes)
    let inproc_cases: &[(&str, &str, &str)] = &[
        (
            "r1-f7-rest-with-spread-tail",
            "declare function externalMutate(x: unknown): void;\ndeclare const extra: unknown[];\nfunction mutateRest(...args: unknown[]) { externalMutate(args[0]); }\n",
            "mutateRest(order, ...extra);",
        ),
        (
            "r1-f8-update-expr-this-call",
            "class Counter { bump() { (this as unknown as { status: number }).status++; } }\n",
            "new Counter().bump.call(order);",
        ),
        (
            "r1-f8-inproc-chain-delete",
            "",
            "delete (id ? order : null)?.status;",
        ),
        (
            "r1-f9-unmodeled-for-loop-mutating-local",
            "class RowPatcher { patch() { (this as unknown as { status: OrderStatus }).status = OrderStatus.PAID; } }\n",
            "for (let i = 0; i < 1; i++) { new RowPatcher().patch.call(order); }",
        ),
        (
            "r1-f10-new-box-passed-to-external",
            "declare function externalMutate(x: unknown): void;\nclass Box { constructor(public row: unknown) {} }\n",
            "externalMutate(new Box(order));",
        ),
        (
            "r1-f10-closure-capturing-row-passed-to-external",
            "declare function externalMutate(x: unknown): void;\n",
            "externalMutate(() => order);",
        ),
        (
            "r1-f10-array-slice-passed-to-external",
            "declare function externalMutate(x: unknown): void;\n",
            "const copy = [order].slice(); externalMutate(copy);",
        ),
        (
            "r1-f10-new-unknown-ctor",
            "declare class ExternalMutator { constructor(row: unknown); }\n",
            "new ExternalMutator(order);",
        ),
        (
            "r1-f10-new-class-ctor-body",
            "declare function externalMutate(x: unknown): void;\nclass Wrapper { constructor(row: unknown) { externalMutate(row); } }\n",
            "new Wrapper(order);",
        ),
        (
            "r1-base-call-with-spread-tail",
            "declare const extra: unknown[];\nclass RowPatcher { patch() { (this as unknown as { status: OrderStatus }).status = OrderStatus.PAID; } }\n",
            "new RowPatcher().patch.call(order, ...extra);",
        ),
    ];

    for (name, top, stmt) in inproc_cases {
        let ir = ir_after(CASE_65, &format!("p65-{name}"), |root| {
            let svc = root.join("src/orders/orders.service.ts");
            if !top.is_empty() {
                edit(
                    &svc,
                    "@Injectable()\nexport class OrdersService {",
                    &format!("{top}@Injectable()\nexport class OrdersService {{"),
                );
            }
            edit(
                &svc,
                "      if (order.status !== OrderStatus.PAID) {",
                &format!("      {stmt}\n      if (order.status !== OrderStatus.PAID) {{"),
            );
        });
        let ship_body = &ir["processes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "OrdersController.ship")
            .expect("ship process")["body"];
        let mut ifs = Vec::new();
        fn collect_ifs<'v>(v: &'v Value, out: &mut Vec<&'v Value>) {
            match v {
                Value::Object(o) => {
                    if o.get("op").and_then(Value::as_str) == Some("if") {
                        out.push(v);
                    }
                    o.values().for_each(|x| collect_ifs(x, out));
                }
                Value::Array(a) => a.iter().for_each(|x| collect_ifs(x, out)),
                _ => {}
            }
        }
        collect_ifs(ship_body, &mut ifs);
        assert!(
            ifs.iter()
                .all(|op| !op["cond"].to_string().contains("\"order\"")),
            "{name}: order.status was NOT distrusted! ifs={ifs:?}"
        );
    }

    // F10-2 & base note: `let b = wallet.balance; externalMutate(b);` and
    // `const d = job.leasedAt; externalMutate(d);` must distrust numeric/time checks.
    let ir_dec = ir_after("27-wallet-decimal", "p65-r1-f10-let-decimal", |root| {
        let svc = root.join("src/wallets/wallets.service.ts");
        edit(
            &svc,
            "      if (wallet.balance.lt(value)) {",
            "      let b = wallet.balance;\n      audit(b);\n      b = wallet.balance;\n      if (wallet.balance.lt(value)) {",
        );
        let text = fs::read_to_string(&svc).expect("wallets.service.ts");
        fs::write(
            &svc,
            format!("import {{ audit }} from 'audit-trail';\n{text}"),
        )
        .expect("wallets.service.ts");
    });
    let mut dec_ifs = Vec::new();
    ops_at(
        &ir_dec["processes"],
        "src/wallets/wallets.service.ts:40:7",
        &mut dec_ifs,
    );
    assert!(
        dec_ifs.iter().all(|op| op["cond"] == "opaque"),
        "r1-f10-let-decimal: wallet.balance test must be opaque: {dec_ifs:?}"
    );

    let ir_time = ir_after(LEASE, "p65-r1-base-bound-date", |root| {
        let svc = root.join("src/jobs/jobs.service.ts");
        edit(
            &svc,
            "    const leasedAt = job.leasedAt?.getTime() ?? 0;\n",
            "    const d = job.leasedAt;\n    const leasedAt = d?.getTime() ?? 0;\n    if (d) audit(d);\n",
        );
        let text = fs::read_to_string(&svc).expect("jobs.service.ts");
        fs::write(
            &svc,
            format!("import {{ audit }} from 'audit-trail';\n{text}"),
        )
        .expect("jobs.service.ts");
    });
    let mut time_ifs = Vec::new();
    ops_at(
        &ir_time["processes"],
        "src/jobs/jobs.service.ts:35:5",
        &mut time_ifs,
    );
    assert!(
        !time_ifs.is_empty()
            && time_ifs
                .iter()
                .all(|op| !op["cond"].to_string().contains("elapsed")),
        "r1-base-bound-date: bound Date mutated before compare must not emit elapsed: {time_ifs:?}"
    );
}

/// Regression tests for every soundness gap found in Soundness Review Round 2.
#[test]
fn round2_soundness_review_regressions() {
    fn ship_body(ir: &Value) -> &Value {
        &ir["processes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "OrdersController.ship")
            .expect("ship process")["body"]
    }
    fn collect_ifs<'v>(v: &'v Value, out: &mut Vec<&'v Value>) {
        match v {
            Value::Object(o) => {
                if o.get("op").and_then(Value::as_str) == Some("if") {
                    out.push(v);
                }
                o.values().for_each(|x| collect_ifs(x, out));
            }
            Value::Array(a) => a.iter().for_each(|x| collect_ifs(x, out)),
            _ => {}
        }
    }

    // Project-wide / WriteSet regressions (R2 F1, F2, F5, F6, F10).
    let project_wide_cases: &[(&str, &str)] = &[
        (
            "r2-f1-destructured-class-expr",
            "const { C } = class {\n\
               static C = function (x: any) { return x; } as unknown as new (x: any) => any;\n\
             };\n\
             export function tamper(x: any) {\n\
               new C(x).status = 'PAID';\n\
             }\n",
        ),
        (
            "r2-f2-ts-instantiation-member-call",
            "export function tamper(x: any) {\n\
               const box = {\n\
                 sub: {} as any,\n\
                 fn: function <T>(this: any, v: T) { this.sub = v; },\n\
               };\n\
               (box.fn<any>)(x);\n\
               box.sub.status = 'PAID';\n\
             }\n",
        ),
        (
            "r2-f2-ts-instantiation-array-fill",
            "export function tamper(x: any) {\n\
               const arr: any[] = [{}];\n\
               (arr.fill<any>)(x);\n\
               arr[0].status = 'PAID';\n\
             }\n",
        ),
        (
            "r2-f5a-define-getter",
            "export function tamper() {\n\
               (Object.prototype as any).__defineGetter__('status', () => 'PAID');\n\
             }\n",
        ),
        (
            "r2-f5b-aliased-object-proto-setter",
            "const op = Object.prototype;\n\
             Object.defineProperty(op, 'hook', {\n\
               set(this: any, v: any) { this.sub = v; },\n\
             });\n\
             export function tamper(x: any) {\n\
               const box = { sub: {} as any };\n\
               (box as any).hook = x;\n\
               box.sub.status = 'PAID';\n\
             }\n",
        ),
        (
            "r2-f10-array-string-key-proto",
            "export function tamper() {\n\
               const arr: any = [{}];\n\
               arr['map'].status = 'PAID';\n\
             }\n",
        ),
        (
            "r2-f10-array-static-prop-proto",
            "export function tamper() {\n\
               const arr: any = [{}];\n\
               arr.map.status = 'PAID';\n\
             }\n",
        ),
    ];

    for (name, extra_file) in project_wide_cases {
        let ir = ir_after(CASE_65, &format!("p65-{name}"), |root| {
            add_file(root, "src/orders/r2_adversarial.ts", extra_file);
        });
        assert!(
            !ship_status_trusted(&ir),
            "{name}: order.status was NOT distrusted!"
        );
    }

    // R2 F6: decorated class `this.step = ...` must distrust fields on
    // unrelated class instances, and `mutate(this as any)` / `mutate({ self: this })` /
    // `mutate(...[this])` / `tag`${this}`` inside a class constructor must distrust
    // that class's fields.
    let ir_dec_cls = ir_after(CASE_65, "p65-r2-f6-decorated-class-this-write", |root| {
        let svc = root.join("src/orders/orders.service.ts");
        edit(
            &svc,
            "@Injectable()\nexport class OrdersService {",
            "function Mixin<T>(cls: T): T { return cls; }\n\
             @Mixin\n\
             class DecoratedMutator {\n\
               step = 0;\n\
               constructor() { (this as any).step = 2; }\n\
             }\n\
             class TargetHolder {\n\
               readonly step = 1;\n\
               check(s: OrderStatus) { return this.step === 1 ? s : OrderStatus.CANCELLED; }\n\
             }\n\
             @Injectable()\nexport class OrdersService {",
        );
        edit(
            &svc,
            "      if (order.status !== OrderStatus.PAID) {",
            "      const holder = new TargetHolder();\n      if (holder.check(order.status) !== OrderStatus.PAID) {",
        );
    });
    let mut dec_cls_ifs = Vec::new();
    collect_ifs(ship_body(&ir_dec_cls), &mut dec_cls_ifs);
    assert!(
        dec_cls_ifs
            .iter()
            .all(|op| !op["cond"].to_string().contains("\"order\"")),
        "r2-f6-decorated-class-this-write: decorated class this.step write did not distrust holder.step! ifs={dec_cls_ifs:?}"
    );

    for (name, ctor_stmt) in [
        ("r2-f6-same-ts-as", "mutate(this as any);"),
        ("r2-f6-same-obj-wrap", "mutate({ self: this });"),
        ("r2-f6-same-arr-spread", "mutate(...[this]);"),
        ("r2-f6-same-tagged", "tag`${this}`;"),
    ] {
        let ir = ir_after(CASE_65, &format!("p65-{name}"), |root| {
            let svc = root.join("src/orders/orders.service.ts");
            let text = fs::read_to_string(&svc).expect("orders.service.ts");
            fs::write(
                &svc,
                format!("import {{ mutate, tag }} from 'external-lib';\n{text}"),
            )
            .expect("orders.service.ts");
            edit(
                &svc,
                "@Injectable()\nexport class OrdersService {",
                &format!(
                    "class TargetHolder {{\n\
                       readonly step = 1;\n\
                       constructor() {{ {ctor_stmt} }}\n\
                       check(s: OrderStatus) {{ return this.step === 1 ? s : OrderStatus.CANCELLED; }}\n\
                     }}\n\
                     @Injectable()\nexport class OrdersService {{"
                ),
            );
            edit(
                &svc,
                "      if (order.status !== OrderStatus.PAID) {",
                "      const holder = new TargetHolder();\n      if (holder.check(order.status) !== OrderStatus.PAID) {",
            );
        });
        let mut ifs = Vec::new();
        collect_ifs(ship_body(&ir), &mut ifs);
        assert!(
            ifs.iter()
                .all(|op| !op["cond"].to_string().contains("\"order\"")),
            "{name}: TargetHolder.step was NOT distrusted! ifs={ifs:?}"
        );
    }

    // In-process interpreter regressions (R2 F3, F4, F7, F8, F9, F11).
    let in_process_cases: &[(&str, &str, &str)] = &[
        (
            "r2-f3-delete-chain-nonnull",
            "",
            "delete (order as any)?.status!;",
        ),
        (
            "r2-f4-computed-method-call-row",
            "",
            "const m = 'mut' + 'ate'; (order as any)[m]();",
        ),
        (
            "r2-f4-computed-method-call-row-dynamic",
            "",
            "const m: string = id; (order as any)[m]();",
        ),
        (
            "r2-f7-spread-after-unknown-spread",
            "declare function mutate(...args: any[]): void;\ndeclare const extra: any[];\n",
            "mutate(...extra, ...[order]);",
        ),
        (
            "r2-f7-apply-array-like",
            "declare function mutate(x: any): void;\nfunction run(x: any) { mutate(x); }\n",
            "run.apply(null, { 0: order, length: 1 } as any);",
        ),
        (
            "r2-f7-recursive-helper-mutates",
            "declare function mutate(x: any): void;\nfunction rec(o: any, d: number): void { if (d === 1) mutate(o); else rec(o, d + 1); }\n",
            "rec(order, 0);",
        ),
        (
            "r2-f8-tagged-template-param",
            "declare function tag(s: TemplateStringsArray, ...v: any[]): void;\n",
            "tag`${order}`;",
        ),
        (
            "r2-f8-tagged-template-receiver",
            "",
            "(order as any).mutate`x`;",
        ),
        (
            "r2-f8-new-side-effect-field-init",
            "declare function mutate(x: any): void;\nclass Box { _ = mutate(this.o); constructor(public o: any) {} }\n",
            "new Box(order);",
        ),
        (
            "r2-f8-new-decorated-class",
            "function Dec(c: any) { return c; }\n@Dec\nclass DecBox { constructor(public o: any) {} }\n",
            "new DecBox(order);",
        ),
        (
            "r2-f9-try-finally-mutates",
            "declare function mutate(x: any): void;\nfunction noop() {}\n",
            "try { noop(); } finally { mutate(order); }",
        ),
        (
            "r2-f9-for-of-large-array",
            "declare function mutate(x: any): void;\n",
            "const big: any[] = [order, {}, {}, {}, {}, {}, {}, {}, {}, {}]; for (const item of big) { mutate(item); }",
        ),
        (
            "r2-f11-array-unknown-spread",
            "declare function mutate(x: any): void;\ndeclare const extra: any[];\n",
            "mutate([order, ...extra]);",
        ),
        (
            "r2-f11-object-computed-key",
            "declare function mutate(x: any): void;\n",
            "const dynKey: string = id; mutate({ [dynKey]: order });",
        ),
        (
            "r2-f11-object-overridable-spread",
            "declare function mutate(x: any): void;\ndeclare const extra: any;\n",
            "mutate({ order, ...extra });",
        ),
        (
            "r2-f11-conditional-merge",
            "declare function mutate(x: any): void;\n",
            "const target = id.length > 0 ? order : {}; mutate(target);",
        ),
    ];

    for (name, top, stmt) in in_process_cases {
        let ir = ir_after(CASE_65, &format!("p65-{name}"), |root| {
            let svc = root.join("src/orders/orders.service.ts");
            if !top.is_empty() {
                edit(
                    &svc,
                    "@Injectable()\nexport class OrdersService {",
                    &format!("{top}@Injectable()\nexport class OrdersService {{"),
                );
            }
            edit(
                &svc,
                "      if (order.status !== OrderStatus.PAID) {",
                &format!("      {stmt}\n      if (order.status !== OrderStatus.PAID) {{"),
            );
        });
        let mut ifs = Vec::new();
        collect_ifs(ship_body(&ir), &mut ifs);
        assert!(
            ifs.iter()
                .all(|op| !op["cond"].to_string().contains("\"order\"")),
            "{name}: order.status was NOT distrusted! ifs={ifs:?}"
        );
    }

    // R2 F4 Date regressions: computed `leasedAt[m](0)` and aliased `Date.prototype.getTime`.
    let ir_date_computed = ir_after(LEASE, "p65-r2-f4-date-computed-method", |root| {
        let svc = root.join("src/jobs/jobs.service.ts");
        edit(
            &svc,
            "    const leasedAt = job.leasedAt?.getTime() ?? 0;\n",
            "    const m = 'set' + 'Time';\n    (job.leasedAt as any)?.[m](0);\n    const leasedAt = job.leasedAt?.getTime() ?? 0;\n",
        );
    });
    let mut date_ifs = Vec::new();
    ops_at(
        &ir_date_computed["processes"],
        "src/jobs/jobs.service.ts:34:5",
        &mut date_ifs,
    );
    assert!(
        !date_ifs.is_empty()
            && date_ifs
                .iter()
                .all(|op| !op["cond"].to_string().contains("elapsed")),
        "r2-f4-date-computed-method: computed Date method call must not emit elapsed: {date_ifs:?}"
    );

    let ir_date_computed_dyn = ir_after(LEASE, "p65-r2-f4-date-computed-dynamic", |root| {
        let svc = root.join("src/jobs/jobs.service.ts");
        edit(
            &svc,
            "    const leasedAt = job.leasedAt?.getTime() ?? 0;\n",
            "    const d = job.leasedAt;\n    const m: string = id;\n    (d as any)?.[m](0);\n    const leasedAt = job.leasedAt?.getTime() ?? 0;\n",
        );
    });
    let mut date_dyn_ifs = Vec::new();
    ops_at(
        &ir_date_computed_dyn["processes"],
        "src/jobs/jobs.service.ts:35:5",
        &mut date_dyn_ifs,
    );
    assert!(
        !date_dyn_ifs.is_empty()
            && date_dyn_ifs
                .iter()
                .all(|op| !op["cond"].to_string().contains("elapsed")),
        "r2-f4-date-computed-dynamic: dynamic computed Date method call must not emit elapsed: {date_dyn_ifs:?}"
    );

    let ir_date_proto = ir_after(LEASE, "p65-r2-f4-date-proto-gettime", |root| {
        add_file(
            root,
            "src/jobs/date_tamper.ts",
            "const dp = Date.prototype;\ndp.getTime = () => 0;\n",
        );
    });
    let mut proto_ifs = Vec::new();
    ops_at(
        &ir_date_proto["processes"],
        "src/jobs/jobs.service.ts:32:5",
        &mut proto_ifs,
    );
    assert!(
        !proto_ifs.is_empty()
            && proto_ifs
                .iter()
                .all(|op| !op["cond"].to_string().contains("elapsed")),
        "r2-f4-date-proto-gettime: aliased Date.prototype.getTime overwrite must not emit elapsed: {proto_ifs:?}"
    );
}
