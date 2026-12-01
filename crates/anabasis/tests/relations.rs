//! Ways code changes or misses the relation a promise over two rows reads,
//! from the cross-review of #39: each one, written into the fixed twin of
//! corpus case 28 (where the show's row lock keeps two holds of one seat
//! apart), must break `one-active-hold-per-seat` again. A model that missed
//! the change would still say "holds": a false pass. Each was seen holding
//! before its fix.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::{BIN, TempDir, copy_project, edit, edits, require_everystate};

const PROMISE: &str = "one-active-hold-per-seat";
const SERVICE: &str = "src/holds/holds.service.ts";
const CONTROLLER: &str = "src/holds/holds.controller.ts";

fn case(case: &str, variant: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/cases")
        .join(case)
        .join(variant)
}

/// The verdict of the promise over two holds after `change` edits a copy of
/// the fixed twin.
fn verdict_after(name: &str, change: impl FnOnce(&Path)) -> String {
    verdict_of(name, &case("28-booking-seats", "fixed"), PROMISE, change)
}

/// The verdict of `promise` after `change` edits a copy of the project `from`.
fn verdict_of(name: &str, from: &Path, promise: &str, change: impl FnOnce(&Path)) -> String {
    require_everystate();
    let dir = TempDir::new(name);
    copy_project(from, &dir.0);
    change(&dir.0);
    let out = Command::new(BIN)
        .args(["check", "--format", "json"])
        .arg(&dir.0)
        .output()
        .expect("run anabasis");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
    report["promises"]
        .as_array()
        .expect("promises")
        .iter()
        .find(|p| p["promise"] == promise)
        .unwrap_or_else(|| panic!("no {promise} in {report}"))["verdict"]
        .as_str()
        .expect("a verdict")
        .to_owned()
}

/// A new entry point `name` calling `HoldsService.extra(id, value)`, whose
/// body is `body`.
fn entry_point(dir: &Path, body: &str) {
    edit(
        &dir.join(CONTROLLER),
        "  @Post('holds/:id/release')",
        "  @Post('extra/:id')\n  extra(@Param('id') id: string, @Body() body: { value: string }) {\n    return this.holds.extra(id, body.value);\n  }\n\n  @Post('holds/:id/release')",
    );
    edit(
        &dir.join(SERVICE),
        "  /** The buyer gave up, or the hold timed out: the seat is free again. */",
        &format!(
            "  async extra(id: string, value: string) {{\n    {body}\n  }}\n\n  /** The buyer gave up, or the hold timed out: the seat is free again. */"
        ),
    );
}

#[test]
fn the_fixed_twin_holds() {
    assert_eq!(verdict_after("rel-fixed", |_| {}), "holds");
}

/// `seat: { connect }` moves a hold to another seat: two active holds of one
/// seat, in one request.
#[test]
fn connecting_a_hold_to_a_seat_sets_its_foreign_key() {
    let change = |dir: &Path| {
        entry_point(
            dir,
            "return this.prisma.seatHold.update({ where: { id }, data: { seat: { connect: { id: value } } } });",
        )
    };
    // The write sets the hold's `seatId` to the id it connects.
    let dir = TempDir::new("rel-connect-hold-ir");
    copy_project(&case("28-booking-seats", "fixed"), &dir.0);
    change(&dir.0);
    let ir = serde_json::to_value(anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{e:?}")))
        .expect("IR as JSON");
    let extra = ir["processes"]
        .as_array()
        .expect("processes")
        .iter()
        .find(|p| p["id"] == "HoldsController.extra")
        .expect("the new entry point");
    assert_eq!(extra["body"].as_array().map(Vec::len), Some(1), "{extra}");
    assert_eq!(extra["body"][0]["op"], "write", "{extra}");
    assert_eq!(extra["body"][0]["set"]["seatId"], "body.value", "{extra}");
    assert_eq!(verdict_after("rel-connect-hold", change), "violated");
}

/// `show: { connect }` moves a seat to another show: two holds of one seat
/// then lock two shows.
#[test]
fn connecting_a_seat_to_a_show_changes_seat_show_id() {
    let v = verdict_after("rel-connect-seat", |dir| {
        entry_point(
            dir,
            "await this.prisma.seat.update({ where: { id }, data: { show: { connect: { id: value } } } });",
        )
    });
    assert_eq!(v, "violated");
}

/// The show's side: `seats: { connect }` changes the seat's `showId` too.
#[test]
fn connecting_from_the_parent_changes_the_child() {
    let v = verdict_after("rel-connect-parent", |dir| {
        entry_point(
            dir,
            "await this.prisma.show.update({ where: { id: value }, data: { seats: { connect: [{ id }] } } });",
        )
    });
    assert_eq!(v, "violated");
}

/// The `update` part of an `upsert` moves the seat.
#[test]
fn an_upsert_sets_relations() {
    let v = verdict_after("rel-upsert", |dir| {
        entry_point(
            dir,
            "await this.prisma.seat.upsert({ where: { id }, create: { label: id, showId: value }, update: { showId: value } });",
        )
    });
    assert_eq!(v, "violated");
}

/// Raw SQL that updates the Seat table may change `showId`.
#[test]
fn raw_sql_may_change_relations() {
    let v = verdict_after("rel-raw", |dir| {
        entry_point(
            dir,
            "await this.prisma.$executeRaw`UPDATE \"Seat\" SET \"showId\" = ${value} WHERE id = ${id}`;",
        )
    });
    assert_eq!(v, "violated");
}

/// `skip: 1` finds nothing although one hold matches: the read is not exact.
#[test]
fn a_read_that_skips_is_not_exact() {
    let v = verdict_after("rel-skip", |dir| {
        edit(
            &dir.join(SERVICE),
            "{ where: { seatId, status: HoldStatus.ACTIVE } }",
            "{ where: { seatId, status: HoldStatus.ACTIVE }, skip: 1 }",
        )
    });
    assert_eq!(v, "violated");
}

/// At REPEATABLE READ the read sees the snapshot the transaction took at its
/// first statement, before it waited for the show's lock: it misses the hold
/// the other transaction committed meanwhile.
#[test]
fn a_snapshot_read_may_miss_what_committed_after_it() {
    let v = verdict_after("rel-rr", |dir| {
        edit(
            &dir.join(SERVICE),
            "      return tx.seatHold.create({ data: { showId: seat.showId, seatId, holder } });\n    });",
            "      return tx.seatHold.create({ data: { showId: seat.showId, seatId, holder } });\n    }, { isolationLevel: 'RepeatableRead' });",
        )
    });
    assert_eq!(v, "violated");
}

/// A seat whose `showId` may be null locks no show.
#[test]
fn a_foreign_key_that_may_be_null_names_no_row() {
    let v = verdict_after("rel-optional", |dir| {
        edits(
            &dir.join("prisma/schema.prisma"),
            &[(
                "  showId String\n  show   Show       @relation(fields: [showId], references: [id])",
                "  showId String?\n  show   Show?      @relation(fields: [showId], references: [id])",
            )],
        )
    });
    assert_eq!(v, "violated");
}

/// The buggy twin with nothing that names a hold by its id: no statement
/// needs to know a hold was created first. Its model of two rows must still
/// run (it once used `born` without declaring it).
#[test]
fn a_model_of_two_rows_with_no_named_row_runs() {
    let v = verdict_of(
        "rel-norel",
        &case("28-booking-seats", "buggy"),
        PROMISE,
        |dir| {
            edit(
                &dir.join(CONTROLLER),
                "  @Post('holds/:id/release')\n  release(@Param('id') id: string) {\n    return this.holds.release(id);\n  }\n",
                "",
            )
        },
    );
    assert_eq!(v, "violated");
}

/// An honest provider acts once per payment. A promise over two payments
/// cannot share one provider state between them: a charged payment next to
/// a declined one breaks it, as any day.
#[test]
fn a_provider_is_not_shared_between_two_rows() {
    let v = verdict_of(
        "rel-provider",
        &case("39-payment-honest-provider", "fixed"),
        "no-paid-next-to-failed",
        |dir| {
            edit(
                &dir.join("src/payments/payments.service.ts"),
                "data: { id: paymentId, orderRef, amount, storeCredit }",
                "data: { orderRef, amount, storeCredit }",
            );
            let promises = dir.join("anabasis.promises.ts");
            let text = std::fs::read_to_string(&promises).expect("promises");
            std::fs::write(
                &promises,
                format!("{text}promise<Payment>('no-paid-next-to-failed', (a, b) => a.status !== 'PAID' || b.status !== 'FAILED');\n"),
            )
            .expect("write promises");
        },
    );
    assert_eq!(v, "violated");
}
