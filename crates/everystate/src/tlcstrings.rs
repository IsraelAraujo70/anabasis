//! The strings TLC has in its table besides those of the specification, in the order it makes them
//! (see "String order" in ARCHITECTURE.md). They were read from the table of TLC itself (the nightly of
//! 2026-11-06) after a run.
use crate::intern::str_id;

/// What is needed of a standard module that is implemented in Rust, for the order of the strings: the
/// modules it extends and instantiates, the images of its tokens (each once, in the order of the text) and
/// its strings. Made from the modules in TLC's jar with `lexer::lex` and `parser::relatives`.
pub struct Std {
    pub name: &'static str,
    pub extends: &'static [&'static str],
    pub insts: &'static [&'static str],
    pub strings: &'static [&'static str],
    pub tokens: &'static [&'static str],
}
static STD: &[Std] = &[
    Std {
        name: "Naturals",
        extends: &[],
        insts: &[],
        strings: &[],
        tokens: &[
            "-------------------------------- MODULE", "Naturals", "----------------------------", "Nat", "==", "{",
            "}", "a", "+", "b", ",", "-", "CHOOSE", "n", ":", "=", "*", "TRUE", "^", "<", ">", "\\leq", "\\geq", "%",
            "\\div", "..", "=============================================================================",
        ],
    },
    Std {
        name: "Integers",
        extends: &["Naturals"],
        insts: &[],
        strings: &[],
        tokens: &[
            "-------------------------------- MODULE", "Integers", "----------------------------", "EXTENDS",
            "Naturals", "Int", "==", "{", "}", "-.", "a", "0", "-",
            "=============================================================================",
        ],
    },
    Std {
        name: "Reals",
        extends: &["Integers"],
        insts: &[],
        strings: &["Reals"],
        tokens: &[
            "-------------------------------- MODULE", "Reals", "-------------------------------", "EXTENDS",
            "Integers", "Real", "==", "\"Reals\"", "a", "/", "b", "CHOOSE", "m", "\\in", ":", "*", "=", "Infinity",
            "i", "(", "\\notin", ")", "/\\", "\\A", "r", ">",
            "=============================================================================",
        ],
    },
    Std {
        name: "Sequences",
        extends: &[],
        insts: &["Naturals"],
        strings: &[],
        tokens: &[
            "------------------------------ MODULE", "Sequences", "-----------------------------", "LOCAL",
            "INSTANCE", "Naturals", "Seq", "(", "S", ")", "==", "UNION", "{", "[", "1", "..", "n", "->", "]", ":",
            "\\in", "Nat", "}", "Len", "s", "CHOOSE", "DOMAIN", "=", "\\o", "t", "i", "+", "|->", "IF", "\\leq",
            "THEN", "ELSE", "-", "Append", ",", "e", "<<", ">>", "Head", "Tail", "CASE", "#", "SubSeq", "m",
            "SelectSeq", "Test", "_", "LET", "F", "0", "IN",
            "=============================================================================",
        ],
    },
    Std {
        name: "FiniteSets",
        extends: &[],
        insts: &["Naturals", "Sequences"],
        strings: &[],
        tokens: &[
            "---------------------------- MODULE", "FiniteSets", "-----------------------------", "LOCAL",
            "INSTANCE", "Naturals", "Sequences", "IsFiniteSet", "(", "S", ")", "==", "\\E", "seq", "\\in", "Seq",
            ":", "\\A", "s", "n", "1", "..", "Len", "[", "]", "=", "Cardinality", "LET", "CS", "T", "SUBSET", "IF",
            "{", "}", "THEN", "0", "ELSE", "+", "\\", "CHOOSE", "x", "IN",
            "=============================================================================",
        ],
    },
    Std {
        name: "Bags",
        extends: &[],
        insts: &["Naturals"],
        strings: &[],
        tokens: &[
            "----------------------------- MODULE", "Bags", "--------------------------------", "LOCAL", "INSTANCE",
            "Naturals", "IsABag", "(", "B", ")", "==", "\\in", "[", "DOMAIN", "->", "{", "n", "Nat", ":", ">", "0",
            "}", "]", "BagToSet", "SetToBag", "S", "e", "|->", "1", "BagIn", ",", "EmptyBag", "B1", "(+)", "B2",
            "\\cup", "IF", "THEN", "ELSE", "+", "(-)", "LET", "-", "IN", "d", "Sum", "f", "DSum", "SUBSET", "elt",
            "CHOOSE", "TRUE", "=", "\\", "BagUnion", "UNION", "\\sqsubseteq", "/\\", "\\subseteq", "\\A", "\\leq",
            "SubBag", "RemoveFromDom", "x", "y", "Combine", "BagSet", "i", "..", "Biggest", "Range", "r", "s",
            "\\geq", "RSB", "BB", "<<", ">>", "BagOfAll", "F", "_", "BagCardinality", "CopiesIn",
            "=============================================================================",
        ],
    },
    Std {
        name: "TLC",
        extends: &[],
        insts: &["Naturals", "Sequences", "FiniteSets"],
        strings: &[],
        tokens: &[
            "------------------------------- MODULE", "TLC", "----------------------------------", "LOCAL",
            "INSTANCE", "Naturals", "Sequences", "FiniteSets",
            "-----------------------------------------------------------------------------", "Print", "(", "out",
            ",", "val", ")", "==", "PrintT", "TRUE", "Assert", "IF", "=", "THEN", "ELSE", "CHOOSE", "v", ":",
            "JavaTime", "n", "\\in", "Nat", "TLCGet", "i", "TLCSet", "d", ":>", "e", "[", "x", "{", "}", "|->", "]",
            "f", "@@", "g", "DOMAIN", "\\cup", "Permutations", "S", "->", "\\A", "w", "\\E", "SortSeq", "s", "Op",
            "_", "LET", "Perm", "p", "1", "..", "Len", "j", "<", "=>", "\\/", "IN", "RandomElement", "Any",
            "ToString", "a", "b", "STRING", ".", "TLCEval",
            "=============================================================================",
        ],
    },
    Std {
        name: "TLCExt",
        extends: &[],
        insts: &["TLC", "Integers"],
        strings: &["Assertion failed"],
        tokens: &[
            "------------------------------- MODULE", "TLCExt", "-------------------------------", "LOCAL",
            "INSTANCE", "TLC", "Integers",
            "-----------------------------------------------------------------------------", "AssertEq", "(", "a",
            ",", "b", ")", "==", "IF", "#", "THEN", "/\\", "PrintT", "\"Assertion failed\"", "=", "ELSE",
            "AssertError", "err", "exp", "LET", "FailsEval", "e", "CHOOSE", "\\in", "BOOLEAN", ":", "TRUE",
            "TLCError", "s", "STRING", "IN", "Assert", "TLCGetOrDefault", "key", "defaultVal", "n", "TLCGetAndSet",
            "Op", "_", "val", "oldVal", "v", "{", "}", "TLCSet", "Trace", "CounterExample", "ToTrace", "CE",
            "TLCModelValue", "str", "ToString", "TLCDefer", "expression", "TLCNoOp", "PickSuccessor", "bool",
            "TLCCache", "closure", "TLCFP", "var", "i", "Int", "TLCEvalDefinition", "definitionName",
            "============================================================================",
        ],
    },
    Std {
        name: "Randomization",
        extends: &[],
        insts: &["Naturals", "FiniteSets"],
        strings: &[],
        tokens: &[
            "-------------------------- MODULE", "Randomization", "------------------------------", "LOCAL",
            "INSTANCE", "Naturals", "FiniteSets", "RandomSubset", "(", "k", ",", "S", ")", "==", "CHOOSE", "T",
            "\\in", "SUBSET", ":", "Cardinality", "=", "RandomSetOfSubsets", "n", "\\leq", "TestRandomSetOfSubsets",
            "[", "i", "1", "..", "5", "|->", "]",
            "=============================================================================",
        ],
    },
    Std {
        name: "_TLCTrace",
        extends: &[],
        insts: &["TLC", "TLCExt", "Sequences", "Naturals"],
        strings: &["console", "CounterExample written: ", "counterexample", "action", "level", "state", "vars"],
        tokens: &[
            "---------------------------- MODULE", "_TLCTrace", "----------------------------", "LOCAL", "INSTANCE",
            "TLC", "TLCExt", "Sequences", "Naturals", "_TLCTraceDeserialize", "(", "absoluteFilename", ")", "==",
            "TRUE", "_TLCTraceSerialize", "val", ",",
            "----------------------------------------------------------------------------", "CONSTANT",
            "_TLCTraceFile", "_TLCTrace0", "verbose", "IF", "CounterExample", ".", "state", "=", "{", "}", "\\/",
            "\"console\"", "\\in", "DOMAIN", "/\\", "[", "]", "FALSE", "THEN", "ELSE", "LET", "trace", "ToTrace",
            "vars", "UNION", "i", ":", "IN", "counterexample", "|->", "PrintT", "\"CounterExample written: \"",
            "\\o", "_TLCTraceSilent", "_TLCTraceInputFile", "_TLCTraceFileDeserialized", "_TLCState", "level",
            "Trace", "_TLCTraceLassoTarget", "actions", "\"counterexample\"", "\"action\"", "\\E", "e", "3", "1",
            "<=", "CHOOSE", "0", "_TLCTraceConstraint", "TLCGet", "\"level\"", "dump", "\"state\"", "\"vars\"",
            "\\A", "pair", "=>", "v", "\\cap", "2", "_TLCTraceView", "lassoTarget", "<<", ">>",
            "=============================================================================",
        ],
    },
];
/// The module TLC makes every root module extend (its POSTCONDITION writes the trace file).
pub const TRACE_MODULE: &str = "_TLCTrace";

pub fn std_module(name: &str) -> Option<&'static Std> {
    STD.iter().find(|s| s.name == name)
}

fn all(strs: &[&str]) {
    for s in strs {
        str_id(s);
    }
}
/// Before the first module is read (the configuration's strings and model values are older).
pub fn before_parsing() {
    all(STATIC);
}
/// After the header of a module (of the first one, in effect).
pub fn after_header() {
    all(PARSER);
}
pub fn before_semantics() {
    all(SEMANTIC);
}
/// After semantic analysis. The later names wait for the first string that evaluation makes outside a
/// constant definition (`intern::arm_late`).
pub fn before_evaluation() {
    all(JAVA_NAMES);
    crate::intern::arm_late();
}

/// TLC's own tables (the built-in operators and their spellings), made before anything is parsed.
const STATIC: &[&str] = &[
    "STRING", "FALSE", "TRUE", "BOOLEAN", "=", "/=", ".", "'", "\\lnot", "\\neg", "\\land", "\\lor", "\\equiv", "=>",
    "SUBSET", "UNION", "DOMAIN", "\\subseteq", "\\in", "\\notin", "\\", "\\intersect", "\\union", "\\times", "~>",
    "[]", "<>", "ENABLED", "UNCHANGED", "\\cdot", "-+->", "$AngleAct", "$BoundedChoose", "$BoundedExists",
    "$BoundedForall", "$CartesianProd", "$Case", "$ConjList", "$DisjList", "$Except", "$FcnApply", "$FcnConstructor",
    "$IfThenElse", "$NonRecursiveFcnSpec", "$Pair", "$RcdConstructor", "$RcdSelect", "$RecursiveFcnSpec", "$Seq",
    "$SetEnumerate", "$SetOfAll", "$SetOfFcns", "$SetOfRcds", "$SF", "$SquareAct", "$SubsetOf", "$TemporalExists",
    "$TemporalForall", "$TemporalWhile", "$Tuple", "$UnboundedChoose", "$UnboundedExists", "$UnboundedForall", "$WF",
    "$Nop", "$Qed", "$Pfcase", "$Have", "$Take", "$Pick", "$Witness", "$Suffices", "***I do not exist***",
    "--TLA+ BUILTINS--", "Formal_0", "Formal_1", "Formal_2", "[", "^", "/", "*", "-", "-.", "+", "^+", "^*", "^#",
    "<", "\\leq", ">", "\\geq", "...", "..", "|", "||", "&&", "&", "$$", "$", "??", "%%", "%", "##", "++", "--", "**",
    "//", "^^", "@@", "!!", "|-", "|=", "-|", "=|", "<:", ":>", ":=", "::=", "\\oplus", "\\ominus", "\\odot",
    "\\oslash", "\\otimes", "\\uplus", "\\sqcap", "\\sqcup", "\\div", "\\wr", "\\star", "\\o", "\\bigcirc",
    "\\bullet", "\\prec", "\\succ", "\\preceq", "\\succeq", "\\sim", "\\simeq", "\\ll", "\\gg", "\\asymp", "\\subset",
    "\\supset", "\\supseteq", "\\approx", "\\cong", "\\sqsubset", "\\sqsubseteq", "\\sqsupset", "\\sqsupseteq",
    "\\doteq", "\\propto", "~", "¬", "□", "◇", "/\\", "∧", "\\/", "∨", "<=>", "≡", "⇔", "#", "≠", "<=", "=<", "≤",
    ">=", "≥", "\\X", "×", "\\cap", "∩", "\\cup", "∪", "\\circ", "∘", "(+)", "⊕", "(-)", "⊖", "(.)", "⊙", "(/)", "⊘",
    "(\\X)", "⊗", "≈", "≔", "≍", "◯", "⩴", "●", "⋅", "≅", "÷", "≐", "‥", "…", "‼", "≫", "⇒", "∈", "⫤", "↝", "≪", "⊣",
    "∉", "⇸", "≺", "⪯", "∝", "⁇", "⊨", "⊢", "∼", "≃", "⊓", "⊔", "⊏", "⊑", "⊐", "⊒", "⋆", "⊂", "⊆", "≻", "⪰", "⊃", "⊇",
    "⊎", "‖", "≀", "⁺", "@",
];
/// The kinds of SANY's syntax tree nodes, made when the first module header has been read.
const PARSER: &[&str] = &[
    "Not a node", "N_ActDecl", "N_ActionExpr", "N_AssumeDecl", "N_AssumeProve", "N_Assumption", "N_BeginModule",
    "N_Body", "N_BoundedQuant", "N_Case", "N_CaseArm", "N_CaseStatement", "N_ChooseStatement", "N_ConjItem",
    "N_ConjList", "N_ConsDecl", "N_DisjItem", "N_DisjList", "N_EndModule", "N_Except", "N_ExceptComponent",
    "N_ExceptSpec", "N_Times", "N_Extends", "N_FairnessExpr", "N_FcnAppl", "N_FcnConst", "N_FieldSet", "N_FieldVal",
    "N_FunctionDefinition", "N_FunctionParam", "N_GeneralId", "N_GenInfixOp", "N_GenNonExpPrefixOp", "N_GenPostfixOp",
    "N_GenPrefixOp", "N_IdentDecl", "N_Real", "N_IdentifierTuple", "N_IdentLHS", "N_IdPrefix", "N_IdPrefixElement",
    "N_IfThenElse", "N_InfixDecl", "N_InfixExpr", "N_InfixLHS", "N_InfixOp", "N_InnerProof", "N_Instance",
    "N_NonLocalInstance", "N_Integer", "N_LeafProof", "N_LetDefinitions", "N_LetIn", "N_MaybeBound", "N_Module",
    "N_ModuleDefinition", "N_NonExpPrefixOp", "N_Number", "N_NumberedAssumeProve", "N_OpApplication", "N_OpArgs",
    "N_OperatorDefinition", "N_OtherArm", "N_ParamDecl", "N_ParamDeclaration", "N_ParenExpr", "N_PostfixDecl",
    "N_PostfixExpr", "N_PostfixLHS", "N_PostfixOp", "N_PrefixDecl", "N_PrefixExpr", "N_PrefixLHS", "N_PrefixOp",
    "N_Proof", "N_ProofLet", "N_ProofName", "N_ProofStatement", "N_ProofStep", "N_QEDStep", "N_QuantBound",
    "N_RcdConstructor", "N_RecordComponent", "N_SetEnumerate", "N_SetOfAll", "N_SetOfFcns", "N_SetOfRcds", "N_String",
    "N_SubsetOf", "N_Substitution", "N_TempDecl", "N_Theorem", "N_Tuple", "N_UnBoundedOrBoundedChoose",
    "N_UnboundedQuant", "N_VariableDeclaration", "Token =", "Token \\in", "N_NewSymb", "N_Lambda", "N_Recursive",
    "N_Label", "N_StructOp", "N_NumerableStep", "N_TerminalProof", "N_UseOrHide", "N_NonExprBody", "N_DefStep",
    "N_HaveStep", "N_TakeStep", "N_WitnessStep", "N_PickStep", "N_CaseStep", "N_AssertStep",
];
/// Made when semantic analysis starts.
const SEMANTIC: &[&str] = &[
    "LAMBDA", "$$InAssume", "nullODN", "nullOpArg", "nullLabelNode",
];
/// Made after semantic analysis: the Java names of the standard modules' operators.
const JAVA_NAMES: &[&str] = &[
    "SelectInSeq", "Insert", "Cons", "error", "getTrace", "assertError", "pickSuccessor", "lassoOrdinal", "tlcDefer",
    "tlcNoOp", "tlcModelValue", "tlcEval2", "tlcFingerprint", "tlcDefByName", "tlcGetOrDefault", "ioSerialize",
    "ioDeserialize", "tlcState",
];
/// Made after TLC has evaluated the constant definitions and before it evaluates anything else: the
/// fields of TLCGet("config") and TLCGet("stats"), the fields of an action's record. So a string that a
/// constant definition makes (the keys of a JSON file it reads) is older than these.
pub const LATE: &[&str] = &[
    "UnnamedAction", "exit", "pause", "config", "spec", "coverage", "install", "id", "behavior", "all", "all:named",
    "mode", "deadlock", "seed", "fingerprint", "worker", "traces", "depth", "aril", "sched", "revision", "timestamp",
    "date", "count", "tag", "calver", "impliedinits", "impliedactions", "invariants", "impliedtemporals", "temporals",
    "inits", "variables", "actionconstraints", "constraints", "stats", "duration", "generated", "diameter", "distinct",
    "initial", "queue", "retries", "distinctvalues", "levelmean", "levelvariance", "bfs", "beginLine", "beginColumn",
    "endLine", "endColumn", "module", "name", "location", "context", "parameters", "_action",
];
