//! Check's folder (`check::fold`, computing with `eval::operations`) must
//! give the values LLVM computes at run time, for every
//! integer width and both float precisions. This test runs thousands of
//! operations both ways: the folder computes them, `lli` runs them on values it cannot
//! fold (volatile loads), and the bits must match; a NaN matches any NaN, as
//! LLVM does not specify which NaN an operation gives. Cases the runtime traps
//! on (division by zero, out-of-range shifts) are left out; the unit tests in
//! src/fold/tests.rs cover them. `MIN / -1` runs through the backend's guard.
//!
//! Each binary operator becomes the MIR operation lowering makes of it
//! (`model::arithmetic::binary_operation`), written with the instruction
//! the backend writes for that operation (`integer_instruction`,
//! `comparison_instruction`, `signed_division`, `cast_instruction`,
//! `saturating_cast`).
//!
//! Runs the `lli` of build/toolchains/native, which scripts/setup.sh puts
//! there: `cargo test -p check --test llvm_parity -- --ignored`; scripts/check.sh runs it. The CI pack has it; an installed
//! LLVM that setup.sh links in must have it too.

use std::fmt::Write;
use std::path::Path;
use std::process::Command;

use bigint::Limbs;
use check::fold::conversions::convert;
use check::fold::operators::binary;
use check::fold::operators::unary;
use llvm::body::cast_instruction;
use llvm::body::comparison_instruction;
use llvm::body::constant_text;
use llvm::body::float_instruction;
use llvm::body::integer_instruction;
use llvm::body::saturating_cast;
use llvm::body::signed_division;
use llvm::link::TOOLCHAIN_FOLDER;
use mir::Class;
use mir::IntegerOp;
use mir::constant;
use model::arithmetic;
use model::semantic_types;
use model::semantic_types::Float;
use model::semantic_types::Integer;
use model::semantic_types::Type;
use tree::operators::BinaryOp;
use tree::operators::UnaryOp;

const WIDTHS: &[u32] = &[
    1, 2, 3, 5, 7, 8, 9, 15, 16, 17, 24, 31, 32, 33, 63, 64, 65, 100, 127, 128, 129, 192, 200, 255,
    256, 257, 511, 1000,
];

/// Each float operator; its LLVM instruction is the backend's (`lowered`).
const FLOAT_BINARY: &[BinaryOp] = &[
    BinaryOp::Add,
    BinaryOp::Subtract,
    BinaryOp::Multiply,
    BinaryOp::Divide,
    BinaryOp::Remainder,
    BinaryOp::EqualTo,
    BinaryOp::NotEqualTo,
    BinaryOp::LessThan,
    BinaryOp::LessOrEqual,
    BinaryOp::GreaterThan,
    BinaryOp::GreaterOrEqual,
];

/// Each integer operator; its LLVM instruction is the backend's.
const BINARY: &[BinaryOp] = &[
    BinaryOp::Add,
    BinaryOp::Subtract,
    BinaryOp::Multiply,
    BinaryOp::Divide,
    BinaryOp::Remainder,
    BinaryOp::ShiftLeft,
    BinaryOp::ShiftRight,
    BinaryOp::BitAnd,
    BinaryOp::BitOr,
    BinaryOp::BitXor,
    BinaryOp::EqualTo,
    BinaryOp::NotEqualTo,
    BinaryOp::LessThan,
    BinaryOp::LessOrEqual,
    BinaryOp::GreaterThan,
    BinaryOp::GreaterOrEqual,
];

fn integer_value(integer: Integer, limbs: &[u64]) -> constant::Value {
    constant::Value::Integer(Limbs::new(integer.bits, limbs))
}

/// xorshift64: the same cases on every run.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// An interesting value of `float`, as its bits widened to an `f64`.
    fn float(&mut self, float: Float) -> u64 {
        const SPECIAL: &[f64] = &[
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.1,
            0.5,
            1.5,
            3.0,
            -7.25,
            1e30,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            f64::MAX,
            f64::MIN_POSITIVE,
        ];
        let pick = self.next();
        let value = match (pick % 3, float) {
            (0, _) => SPECIAL[(pick >> 8) as usize % SPECIAL.len()],
            (1, Float::F32) => f64::from(f32::from_bits(1 + (pick >> 40) as u32 % 64)), // subnormal
            (1, Float::F64) => f64::from_bits(1 + (pick >> 40) % 64),
            (_, Float::F32) => f64::from(f32::from_bits(self.next() as u32)),
            (_, Float::F64) => f64::from_bits(self.next()),
        };
        match float {
            Float::F32 => f64::from(value as f32).to_bits(),
            Float::F64 => value.to_bits(),
        }
    }

    /// An interesting value of `integer`, as limbs before wrapping.
    fn value(&mut self, integer: Integer) -> Vec<u64> {
        let n = integer.bits.div_ceil(64) as usize;
        let ones = vec![u64::MAX; n];
        let mut sign_bit = vec![0; n];
        let top = integer.bits as usize - 1;
        sign_bit[top / 64] = 1 << (top % 64);
        let mut small = vec![0; n];
        small[0] = self.next() % 300;
        match self.next() % 10 {
            0 => vec![0; n],
            1 => [vec![1], vec![0; n - 1]].concat(),
            2 => ones,     // MAX unsigned, -1 signed
            3 => sign_bit, // MIN signed
            4 => sign_bit.iter().map(|&b| b ^ u64::MAX).collect(), // MAX signed
            5 | 6 => small,
            _ => (0..n).map(|_| self.next()).collect(),
        }
    }
}

fn limbs(value: &constant::Value) -> Vec<u64> {
    match value {
        constant::Value::Bool(value) => vec![u64::from(*value)],
        constant::Value::Integer(limbs) => limbs.as_slice().to_vec(),
        constant::Value::Float(bits) => vec![*bits],
        constant::Value::Bytes(_) | constant::Value::Null | constant::Value::Aggregate(_) => {
            unreachable!("this test only evaluates numeric operations")
        }
    }
}

/// `limbs` as an LLVM unsigned hex constant.
fn literal(limbs: &[u64]) -> String {
    let mut text = String::from("u0x");
    for limb in limbs.iter().rev() {
        write!(text, "{limb:016x}").unwrap();
    }
    text
}

/// One integer operation and the bits `eval` gives.
struct Case {
    operation: Operation,
    expected: Vec<u64>,
}

/// A binary operator's MIR operation and right operand, or a unary
/// operator.
enum Operation {
    Binary {
        lowered: arithmetic::BinaryOperation,
        right: constant::Value,
    },
    Unary(UnaryOp),
}

/// The lines that give `left op right`, of the LLVM type `llvm` and the
/// class `class`, as `name`, as the backend writes the operation `lowered`.
fn binary_lines(
    lowered: arithmetic::BinaryOperation,
    class: Class,
    llvm: &str,
    name: &str,
    left: &str,
    right: &str,
) -> String {
    match lowered {
        arithmetic::BinaryOperation::Integer(
            operation @ (IntegerOp::SignedDivide | IntegerOp::SignedRemainder),
        ) => signed_division(name, operation, &llvm, &left, &right, &""),
        arithmetic::BinaryOperation::Integer(operation) => {
            format!(
                "  {name} = {} {llvm} {left}, {right}\n",
                integer_instruction(operation)
            )
        }
        arithmetic::BinaryOperation::Float(operation) => {
            format!(
                "  {name} = {} {llvm} {left}, {right}\n",
                float_instruction(operation)
            )
        }
        arithmetic::BinaryOperation::Compare {
            comparison,
            swapped,
        } => {
            let (left, right) = if swapped {
                (right, left)
            } else {
                (left, right)
            };
            let instruction = comparison_instruction(comparison, class);
            format!("  {name} = {instruction} {llvm} {left}, {right}\n")
        }
    }
}

/// The line that gives the unary `op` of `value`, of the LLVM type `llvm`
/// and the class `class`, as `name`, as lowering makes it: `0 - value`,
/// `-0.0 - value` (so that -(0.0) is -0.0), and `value ^ ones`.
fn unary_line(op: UnaryOp, class: Class, llvm: &str, name: &str, value: &str) -> String {
    let (instruction, left, right) = match (op, class) {
        (UnaryOp::Negate, Class::F32) => (
            "fsub",
            constant_text(class, [1 << 31, 0]).to_string(),
            value,
        ),
        (UnaryOp::Negate, Class::F64) => (
            "fsub",
            constant_text(class, [1 << 63, 0]).to_string(),
            value,
        ),
        (UnaryOp::Negate, _) => (
            integer_instruction(IntegerOp::Subtract),
            "0".to_string(),
            value,
        ),
        (UnaryOp::BitNot, _) => (integer_instruction(IntegerOp::Xor), value.to_string(), "-1"),
        _ => unreachable!("no other unary operator on numbers"),
    };
    format!("  {name} = {instruction} {llvm} {left}, {right}\n")
}

#[test]
#[ignore = "needs lli"]
fn folding_matches_llvm() {
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let mut module = String::new();
    let mut body = String::new(); // one function per integer type: one huge main is slow to compile
    let mut calls = String::new();
    let mut expected = Vec::new();
    for &bits in WIDTHS {
        for signed in [false, true] {
            let integer = Integer { signed, bits };
            let ty = Type::Integer(integer);
            let llvm = format!("i{bits}");
            let function = format!("{}{bits}", if signed { "signed" } else { "unsigned" });
            writeln!(body, "define void @{function}() {{").unwrap();
            writeln!(calls, "  call void @{function}()").unwrap();
            let minus_one = integer_value(integer, &[u64::MAX; 16]);
            let mut sign_bit = vec![0; bits.div_ceil(64) as usize];
            sign_bit[(bits as usize - 1) / 64] = 1 << ((bits - 1) % 64);
            let min = integer_value(integer, &sign_bit);
            let class = Class::integer(bits);
            for iteration in 0..12 {
                // The first signed one is MIN, divided by -1 (the guard).
                let left = if signed && iteration == 0 {
                    min.clone()
                } else {
                    integer_value(integer, &random.value(integer))
                };
                let mut cases = Vec::new();
                for &op in BINARY {
                    let right = match op {
                        BinaryOp::ShiftLeft | BinaryOp::ShiftRight => {
                            integer_value(integer, &[random.next() % u64::from(bits)])
                        }
                        BinaryOp::Divide | BinaryOp::Remainder if left == min => minus_one.clone(),
                        _ => integer_value(integer, &random.value(integer)),
                    };
                    let Ok(value) = binary(op, &ty, &left, &ty, &right) else {
                        continue; // traps at run time
                    };
                    cases.push(Case {
                        operation: Operation::Binary {
                            lowered: arithmetic::binary_operation(op, &ty),
                            right,
                        },
                        expected: limbs(&value),
                    });
                }
                for op in [UnaryOp::Negate, UnaryOp::BitNot] {
                    let value = unary(op, &ty, &left);
                    cases.push(Case {
                        operation: Operation::Unary(op),
                        expected: limbs(&value),
                    });
                }
                for case in cases {
                    let k = expected.len();
                    let is_compare = matches!(
                        case.operation,
                        Operation::Binary {
                            lowered: arithmetic::BinaryOperation::Compare { .. },
                            ..
                        }
                    );
                    let words = if is_compare {
                        1
                    } else {
                        bits.div_ceil(64) as usize
                    };
                    writeln!(module, "@l{k} = global {llvm} {}", literal(&limbs(&left))).unwrap();
                    writeln!(module, "@out{k} = global [{words} x i64] zeroinitializer").unwrap();
                    writeln!(body, "  %l{k} = load volatile {llvm}, ptr @l{k}").unwrap();
                    let (name, left) = (format!("%v{k}"), format!("%l{k}"));
                    let lines = match &case.operation {
                        Operation::Unary(op) => unary_line(*op, class, &llvm, &name, &left),
                        Operation::Binary { lowered, right } => {
                            writeln!(module, "@r{k} = global {llvm} {}", literal(&limbs(right)))
                                .unwrap();
                            writeln!(body, "  %r{k} = load volatile {llvm}, ptr @r{k}").unwrap();
                            binary_lines(*lowered, class, &llvm, &name, &left, &format!("%r{k}"))
                        }
                    };
                    body.push_str(&lines);
                    let from = if is_compare { "i1" } else { llvm.as_str() };
                    let wide = format!("i{}", words * 64);
                    let mut stored = format!("%v{k}");
                    if from != wide {
                        writeln!(body, "  %w{k} = zext {from} %v{k} to {wide}").unwrap();
                        stored = format!("%w{k}");
                    }
                    writeln!(body, "  store {wide} {stored}, ptr @out{k}").unwrap();
                    writeln!(body, "  call void @print(ptr @out{k}, i64 {words})").unwrap();
                    expected.push(
                        case.expected[..words]
                            .iter()
                            .rev()
                            .map(|w| format!("{w:016x}"))
                            .collect::<String>(),
                    );
                }
            }
            writeln!(body, "  ret void\n}}\n").unwrap();
        }
    }
    for float in [Float::F32, Float::F64] {
        let ty = Type::Float(float);
        let (llvm, function, class) = match float {
            Float::F32 => ("float", "float32", Class::F32),
            Float::F64 => ("double", "float64", Class::F64),
        };
        writeln!(body, "define void @{function}() {{").unwrap();
        writeln!(calls, "  call void @{function}()").unwrap();
        for _ in 0..300 {
            let left = random.float(float);
            // Each binary operator's operation and right operand, then `-`.
            let mut cases: Vec<(Option<(arithmetic::BinaryOperation, u64)>, constant::Value)> =
                FLOAT_BINARY
                    .iter()
                    .map(|&op| {
                        let right = random.float(float);
                        let value = binary(
                            op,
                            &ty,
                            &constant::Value::Float(left),
                            &ty,
                            &constant::Value::Float(right),
                        );
                        (
                            Some((arithmetic::binary_operation(op, &ty), right)),
                            value.unwrap(),
                        )
                    })
                    .collect();
            cases.push((
                None,
                unary(UnaryOp::Negate, &ty, &constant::Value::Float(left)),
            ));
            for (case, value) in cases {
                let k = expected.len();
                // A double hex constant: exact for an f32 value too.
                writeln!(module, "@l{k} = global {llvm} 0x{left:016X}").unwrap();
                writeln!(module, "@out{k} = global [1 x i64] zeroinitializer").unwrap();
                writeln!(body, "  %l{k} = load volatile {llvm}, ptr @l{k}").unwrap();
                let is_compare =
                    matches!(case, Some((arithmetic::BinaryOperation::Compare { .. }, _)));
                let (name, operand) = (format!("%v{k}"), format!("%l{k}"));
                let lines = match case {
                    None => unary_line(UnaryOp::Negate, class, llvm, &name, &operand),
                    Some((lowered, right)) => {
                        writeln!(module, "@r{k} = global {llvm} 0x{right:016X}").unwrap();
                        writeln!(body, "  %r{k} = load volatile {llvm}, ptr @r{k}").unwrap();
                        binary_lines(lowered, class, llvm, &name, &operand, &format!("%r{k}"))
                    }
                };
                body.push_str(&lines);
                let stored = match (is_compare, float) {
                    (true, _) => format!("zext i1 %v{k} to i64"),
                    (false, Float::F32) => {
                        writeln!(body, "  %d{k} = fpext float %v{k} to double").unwrap();
                        format!("bitcast double %d{k} to i64")
                    }
                    (false, Float::F64) => format!("bitcast double %v{k} to i64"),
                };
                writeln!(body, "  %w{k} = {stored}").unwrap();
                writeln!(body, "  store i64 %w{k}, ptr @out{k}").unwrap();
                writeln!(body, "  call void @print(ptr @out{k}, i64 1)").unwrap();
                expected.push(match value {
                    constant::Value::Float(bits) if f64::from_bits(bits).is_nan() => {
                        "nan".to_string()
                    }
                    value => format!("{:016x}", limbs(&value)[0]),
                });
            }
        }
        writeln!(body, "  ret void\n}}\n").unwrap();
    }
    let mut declarations = String::new();
    write_conversions(
        &mut random,
        &mut module,
        &mut body,
        &mut calls,
        &mut declarations,
        &mut expected,
    );
    let program = format!(
        "{module}
{declarations}
@format = private constant [8 x i8] c\"%016llx\\00\"
@newline = private constant [2 x i8] c\"\\0A\\00\"
declare i32 @printf(ptr, ...)

define void @print(ptr %words, i64 %count) {{
entry:
  br label %loop
loop:
  %i = phi i64 [ %count, %entry ], [ %next, %loop ]
  %next = sub i64 %i, 1
  %at = getelementptr i64, ptr %words, i64 %next
  %word = load i64, ptr %at
  call i32 (ptr, ...) @printf(ptr @format, i64 %word)
  %done = icmp eq i64 %next, 0
  br i1 %done, label %end, label %loop
end:
  call i32 (ptr, ...) @printf(ptr @newline)
  ret void
}}

{body}
define i32 @main() {{
{calls}  ret i32 0
}}
"
    );
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("llvm_parity.ll");
    std::fs::write(&path, program).unwrap();
    let lli = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../build")
        .join(TOOLCHAIN_FOLDER)
        .join("bin/lli");
    let output = Command::new(lli)
        .arg(&path)
        .output()
        .expect("build/toolchains/native has lli (scripts/setup.sh puts it there)");
    assert!(
        output.status.success(),
        "lli failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<_> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(lines.len(), expected.len());
    let mut mismatches = 0;
    for (k, (expected, line)) in expected.iter().zip(&lines).enumerate() {
        let nan = || f64::from_bits(u64::from_str_radix(line, 16).unwrap()).is_nan();
        if expected != line && !(expected == "nan" && nan()) {
            mismatches += 1;
            if mismatches <= 5 {
                eprintln!("case {k}: eval {expected}\n           llvm {line}");
            }
        }
    }
    assert_eq!(
        mismatches,
        0,
        "{mismatches} of {} cases differ (module at {})",
        expected.len(),
        path.display()
    );
    eprintln!("{} cases match", expected.len());
}

/// The LLVM type of `ty`.
fn llvm_type(ty: &Type) -> String {
    match ty {
        Type::Bool => "i1".to_string(),
        Type::Integer(integer) => format!("i{}", integer.bits),
        Type::Float(Float::F32) => "float".to_string(),
        Type::Float(Float::F64) => "double".to_string(),
        _ => unreachable!("only numbers and `bool` convert"),
    }
}

/// Adds a case for conversions from each number type and `bool` to number
/// types, as check allows them, each from a few values that `convert` folds
/// and LLVM computes with the backend's instructions.
fn write_conversions(
    random: &mut Random,
    module: &mut String,
    body: &mut String,
    calls: &mut String,
    declarations: &mut String,
    expected: &mut Vec<String>,
) {
    let mut types = vec![Type::Bool, Type::Float(Float::F32), Type::Float(Float::F64)];
    // Integers wider than 1024 bits reach past every `f64`.
    for &bits in WIDTHS.iter().chain(&[1025, 1100]) {
        for signed in [false, true] {
            types.push(Type::Integer(Integer { signed, bits }));
        }
    }
    // The cast check gives each pair, which lowering and the folder use.
    let mut table = semantic_types::Types::new(machine::Machine::named("x86_64-linux").unwrap());
    let ids: Vec<semantic_types::TypeId> =
        types.iter().map(|ty| table.intern(ty.clone())).collect();
    let mut declared = std::collections::HashSet::new();
    for (index, from) in types.iter().enumerate() {
        let function = format!("convert{index}");
        writeln!(body, "define void @{function}() {{").unwrap();
        writeln!(calls, "  call void @{function}()").unwrap();
        let from_llvm = llvm_type(from);
        for (to_index, to) in types.iter().enumerate() {
            let cast = || match table.conversion(ids[index], ids[to_index]) {
                semantic_types::Conversion::Implicit(cast)
                | semantic_types::Conversion::NeedsCast(cast) => cast,
                other => unreachable!("{from:?} to {to:?} is {other:?}"),
            };
            let instruction = match (from, to) {
                _ if from == to => continue,
                (_, Type::Bool) | (Type::Bool, Type::Float(_)) => continue,
                (&Type::Float(float), &Type::Integer(integer)) => {
                    let (intrinsic, _) = saturating_cast(cast(), float.class());
                    if declared.insert(intrinsic.clone()) {
                        writeln!(
                            declarations,
                            "declare i{} @{intrinsic}({from_llvm})",
                            integer.bits
                        )
                        .unwrap();
                    }
                    format!("saturate {intrinsic}")
                }
                // Of one width (a `bool` is 1 bit): LLVM needs no instruction.
                (
                    Type::Integer(Integer { bits: from, .. }),
                    Type::Integer(Integer { bits: to, .. }),
                ) if from == to => "same".to_string(),
                (Type::Bool, Type::Integer(Integer { bits: 1, .. })) => "same".to_string(),
                // The conversion lowering makes.
                _ => cast_instruction(cast()).to_string(),
            };
            for _ in 0..3 {
                let value = match from {
                    Type::Bool => constant::Value::Bool(random.next() % 2 == 1),
                    Type::Integer(integer) => integer_value(*integer, &random.value(*integer)),
                    Type::Float(float) => constant::Value::Float(match random.next() % 3 {
                        // A whole number or a fraction near the integers' ranges.
                        0 => {
                            let shift = random.next() % 140;
                            let magnitude =
                                (random.next() >> 11) as f64 * 2f64.powi(shift as i32 - 60);
                            let value = if random.next().is_multiple_of(2) {
                                magnitude
                            } else {
                                -magnitude
                            };
                            match float {
                                Float::F32 => f64::from(value as f32).to_bits(),
                                Float::F64 => value.to_bits(),
                            }
                        }
                        _ => random.float(*float),
                    }),
                    _ => unreachable!(),
                };
                let result = convert(cast(), from, to, &value);
                let k = expected.len();
                let source = match &value {
                    constant::Value::Float(bits) => format!("0x{bits:016X}"),
                    value => literal(&limbs(value)),
                };
                writeln!(module, "@l{k} = global {from_llvm} {source}").unwrap();
                writeln!(body, "  %l{k} = load volatile {from_llvm}, ptr @l{k}").unwrap();
                let to_llvm = llvm_type(to);
                if let Some(name) = instruction.strip_prefix("saturate ") {
                    writeln!(body, "  %v{k} = call {to_llvm} @{name}({from_llvm} %l{k})").unwrap();
                } else if instruction == "same" {
                    writeln!(body, "  %v{k} = or {to_llvm} %l{k}, 0").unwrap();
                } else {
                    writeln!(
                        body,
                        "  %v{k} = {instruction} {from_llvm} %l{k} to {to_llvm}"
                    )
                    .unwrap();
                }
                let words = match to {
                    Type::Integer(integer) => integer.bits.div_ceil(64) as usize,
                    _ => 1,
                };
                writeln!(module, "@out{k} = global [{words} x i64] zeroinitializer").unwrap();
                let wide = format!("i{}", words * 64);
                let stored = match to {
                    Type::Float(Float::F32) => {
                        writeln!(body, "  %d{k} = fpext float %v{k} to double").unwrap();
                        format!("bitcast double %d{k} to i64")
                    }
                    Type::Float(_) => format!("bitcast double %v{k} to i64"),
                    _ if to_llvm == wide => format!("add {wide} %v{k}, 0"),
                    _ => format!("zext {to_llvm} %v{k} to {wide}"),
                };
                writeln!(body, "  %w{k} = {stored}").unwrap();
                writeln!(body, "  store {wide} %w{k}, ptr @out{k}").unwrap();
                writeln!(body, "  call void @print(ptr @out{k}, i64 {words})").unwrap();
                expected.push(match result {
                    constant::Value::Float(bits) if f64::from_bits(bits).is_nan() => {
                        "nan".to_string()
                    }
                    result => limbs(&result)[..words]
                        .iter()
                        .rev()
                        .map(|word| format!("{word:016x}"))
                        .collect(),
                });
            }
        }
        writeln!(body, "  ret void\n}}\n").unwrap();
    }
}
