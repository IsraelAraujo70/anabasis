---- MODULE Wide70 ----
\* 70 variables (>32 and >64), constant IF/AND branches, \/ with TRUE inside
\* an action, and all four integer order guards (<, <=, >, >=).
EXTENDS Naturals
CONSTANTS MutantOn, DeadBranch
VARIABLES
    v0, v1, v2, v3, v4, v5, v6, v7, v8, v9,
    v10, v11, v12, v13, v14, v15, v16, v17, v18, v19,
    v20, v21, v22, v23, v24, v25, v26, v27, v28, v29,
    v30, v31, v32, v33, v34, v35, v36, v37, v38, v39,
    v40, v41, v42, v43, v44, v45, v46, v47, v48, v49,
    v50, v51, v52, v53, v54, v55, v56, v57, v58, v59,
    v60, v61, v62, v63, v64, v65, v66, v67, v68, v69

vars == <<
    v0, v1, v2, v3, v4, v5, v6, v7, v8, v9,
    v10, v11, v12, v13, v14, v15, v16, v17, v18, v19,
    v20, v21, v22, v23, v24, v25, v26, v27, v28, v29,
    v30, v31, v32, v33, v34, v35, v36, v37, v38, v39,
    v40, v41, v42, v43, v44, v45, v46, v47, v48, v49,
    v50, v51, v52, v53, v54, v55, v56, v57, v58, v59,
    v60, v61, v62, v63, v64, v65, v66, v67, v68, v69
>>

Init ==
    /\ v0 = 0 /\ v1 = 0 /\ v2 = 0 /\ v3 = 0 /\ v4 = 0 /\ v5 = 0 /\ v6 = 0 /\ v7 = 0 /\ v8 = 0 /\ v9 = 0
    /\ v10 = 0 /\ v11 = 0 /\ v12 = 0 /\ v13 = 0 /\ v14 = 0 /\ v15 = 0 /\ v16 = 0 /\ v17 = 0 /\ v18 = 0 /\ v19 = 0
    /\ v20 = 0 /\ v21 = 0 /\ v22 = 0 /\ v23 = 0 /\ v24 = 0 /\ v25 = 0 /\ v26 = 0 /\ v27 = 0 /\ v28 = 0 /\ v29 = 0
    /\ v30 = 0 /\ v31 = 0 /\ v32 = 0 /\ v33 = 0 /\ v34 = 0 /\ v35 = 0 /\ v36 = 0 /\ v37 = 0 /\ v38 = 0 /\ v39 = 0
    /\ v40 = 0 /\ v41 = 0 /\ v42 = 0 /\ v43 = 0 /\ v44 = 0 /\ v45 = 0 /\ v46 = 0 /\ v47 = 0 /\ v48 = 0 /\ v49 = 0
    /\ v50 = 0 /\ v51 = 0 /\ v52 = 0 /\ v53 = 0 /\ v54 = 0 /\ v55 = 0 /\ v56 = 0 /\ v57 = 0 /\ v58 = 0 /\ v59 = 0
    /\ v60 = 0 /\ v61 = 0 /\ v62 = 0 /\ v63 = 0 /\ v64 = 0 /\ v65 = 0 /\ v66 = 0 /\ v67 = 0 /\ v68 = 0 /\ v69 = 0

Inc0 ==
    /\ v0 < 3
    /\ v0 >= 0
    /\ IF MutantOn THEN v0' = v0 + 2 ELSE v0' = v0 + 1
    /\ UNCHANGED <<
        v1, v2, v3, v4, v5, v6, v7, v8, v9,
        v10, v11, v12, v13, v14, v15, v16, v17, v18, v19,
        v20, v21, v22, v23, v24, v25, v26, v27, v28, v29,
        v30, v31, v32, v33, v34, v35, v36, v37, v38, v39,
        v40, v41, v42, v43, v44, v45, v46, v47, v48, v49,
        v50, v51, v52, v53, v54, v55, v56, v57, v58, v59,
        v60, v61, v62, v63, v64, v65, v66, v67, v68, v69
        >>

\* Action with `TRUE \/ ...` as first conjunct: must enumerate both disjuncts.
OrInAction ==
    /\ (TRUE \/ v1' = 2)
    /\ v0 = 1
    /\ v1 = 0
    /\ (v1' = 1 \/ v1' = 2)
    /\ UNCHANGED <<
        v0, v2, v3, v4, v5, v6, v7, v8, v9,
        v10, v11, v12, v13, v14, v15, v16, v17, v18, v19,
        v20, v21, v22, v23, v24, v25, v26, v27, v28, v29,
        v30, v31, v32, v33, v34, v35, v36, v37, v38, v39,
        v40, v41, v42, v43, v44, v45, v46, v47, v48, v49,
        v50, v51, v52, v53, v54, v55, v56, v57, v58, v59,
        v60, v61, v62, v63, v64, v65, v66, v67, v68, v69
        >>

Inc69 ==
    /\ v0 > 0
    /\ v69 <= 1
    /\ v69' = v69 + 1
    /\ UNCHANGED <<
        v0, v1, v2, v3, v4, v5, v6, v7, v8, v9,
        v10, v11, v12, v13, v14, v15, v16, v17, v18, v19,
        v20, v21, v22, v23, v24, v25, v26, v27, v28, v29,
        v30, v31, v32, v33, v34, v35, v36, v37, v38, v39,
        v40, v41, v42, v43, v44, v45, v46, v47, v48, v49,
        v50, v51, v52, v53, v54, v55, v56, v57, v58, v59,
        v60, v61, v62, v63, v64, v65, v66, v67, v68
        >>

Dead ==
    /\ DeadBranch
    /\ v0' = 1 \div 0
    /\ UNCHANGED <<
        v1, v2, v3, v4, v5, v6, v7, v8, v9,
        v10, v11, v12, v13, v14, v15, v16, v17, v18, v19,
        v20, v21, v22, v23, v24, v25, v26, v27, v28, v29,
        v30, v31, v32, v33, v34, v35, v36, v37, v38, v39,
        v40, v41, v42, v43, v44, v45, v46, v47, v48, v49,
        v50, v51, v52, v53, v54, v55, v56, v57, v58, v59,
        v60, v61, v62, v63, v64, v65, v66, v67, v68, v69
        >>

Next == Inc0 \/ OrInAction \/ Inc69 \/ Dead
Spec == Init /\ [][Next]_vars
FairSpec == Spec /\ WF_vars(Next)

Safe == v0 <= 3 /\ v1 <= 2 /\ v69 <= 2
LivenessBad == <>(v69 = 9)
====
