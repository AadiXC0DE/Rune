"""A weight function that returns None hides an edge."""

import pytest

import networkx as nx


def hide_node_2(u, v, d):
    return None if v == 2 else 1


class TestShortestPaths:
    # As in the project's own tests of the change.
    def test_weight_function_returning_none_skips_edge(self):
        G = nx.DiGraph([(0, 1), (1, 2), (2, 2)])
        distances = {0: 0, 1: 1}
        bf = nx.bellman_ford_predecessor_and_distance(G, 0, weight=hide_node_2)
        assert bf == ({0: [], 1: [0]}, distances)
        gr = nx.goldberg_radzik(G, 0, weight=hide_node_2)
        assert gr == ({0: None, 1: 0}, distances)
        lengths, paths = nx.single_source_bellman_ford(G, 0, weight=hide_node_2)
        assert lengths == distances
        assert paths == {0: [0], 1: [0, 1]}

    def test_johnson(self):
        G = nx.DiGraph([(0, 1), (1, 2)])
        paths = nx.johnson(G, weight=hide_node_2)
        assert paths == {0: {0: [0], 1: [0, 1]}, 1: {1: [1]}, 2: {2: [2]}}

    def test_a_hidden_shortcut_is_not_taken(self):
        G = nx.cycle_graph(6)
        G.add_edge(0, 3)

        def hide(u, v, d):
            return None if {u, v} == {0, 3} else 1

        assert nx.bellman_ford_path_length(G, 0, 3, weight=hide) == 3
        assert nx.goldberg_radzik(G, 0, weight=hide)[1][3] == 3
        assert len(nx.johnson(G, weight=hide)[0][3]) == 4
        assert nx.bellman_ford_path_length(G, 0, 3) == 1

    def test_a_hidden_self_loop_of_a_multigraph(self):
        G = nx.MultiDiGraph([(0, 1), (1, 1)])

        def hide(u, v, d):
            return None if u == v else 1

        assert nx.bellman_ford_predecessor_and_distance(G, 0, weight=hide)[1] == {0: 0, 1: 1}
        assert nx.goldberg_radzik(G, 0, weight=hide)[1] == {0: 0, 1: 1}

    def test_negative_self_loops_are_still_found(self):
        G = nx.DiGraph([(0, 1), (1, 1)])

        def negative(u, v, d):
            return -1 if u == v else None

        with pytest.raises(nx.NetworkXUnbounded):
            nx.bellman_ford_predecessor_and_distance(G, 0, weight=negative)
        with pytest.raises(nx.NetworkXUnbounded):
            nx.goldberg_radzik(G, 0, weight=negative)


class TestBetweenness:
    @pytest.fixture
    def graphs(self):
        G = nx.path_graph(5)
        H = G.copy()
        H.remove_edge(0, 1)
        return G, H, lambda u, v, d: None if {u, v} == {0, 1} else 1

    def test_weight_function_returning_none_skips_edge(self, graphs):
        G, H, hide = graphs
        expected = nx.betweenness_centrality(H, weight="weight", normalized=False)
        assert expected == {0: 0.0, 1: 0.0, 2: 2.0, 3: 2.0, 4: 0.0}
        assert nx.betweenness_centrality(G, weight=hide, normalized=False) == expected

    def test_edges(self, graphs):
        G, H, hide = graphs
        expected = nx.edge_betweenness_centrality(H, weight="weight", normalized=False)
        actual = nx.edge_betweenness_centrality(G, weight=hide, normalized=False)
        assert {e: b for e, b in actual.items() if e != (0, 1)} == expected
        assert actual.get((0, 1), 0) == 0

    def test_subset(self, graphs):
        G, H, hide = graphs
        nodes = {"sources": [0, 1], "targets": [3, 4]}
        expected = nx.betweenness_centrality_subset(H, weight="weight", **nodes)
        assert nx.betweenness_centrality_subset(G, weight=hide, **nodes) == expected
        expected = nx.edge_betweenness_centrality_subset(H, weight="weight", **nodes)
        actual = nx.edge_betweenness_centrality_subset(G, weight=hide, **nodes)
        assert {e: b for e, b in actual.items() if e != (0, 1)} == expected
