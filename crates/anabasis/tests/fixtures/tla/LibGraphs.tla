---- MODULE LibGraphs ----
\* Uses UndirectedGraphs, IsUndirectedGraph and IsStronglyConnected (ConnectedComponents).
EXTENDS Naturals, FiniteSets, UndirectedGraphs
VARIABLE g
Init == g \in { G \in UndirectedGraphs({1, 2, 3}) : IsStronglyConnected(G) }
Next == UNCHANGED g
Inv == IsUndirectedGraph(g) /\ IsStronglyConnected(g)
====
