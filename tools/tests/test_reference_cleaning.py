"""A performer's gallery holds other people: those references must not name the wrong person."""
import numpy as np

from telegram_archive.engines import performer_gallery as pg


def unit(seed, base=None, noise=0.0, dim=128):
    rng = np.random.default_rng(seed)
    v = rng.normal(size=dim).astype(np.float32) if base is None else base + rng.normal(size=dim).astype(np.float32) * noise
    return v / np.linalg.norm(v)


def build(rows):
    ids = [p for p, _ in rows]
    return ids, np.stack([v for _, v in rows])


def test_a_picture_of_someone_else_in_a_gallery_is_dropped():
    a, other = unit(1), unit(2)
    rows = [(1, a)] + [(1, unit(10 + i, a, 0.02)) for i in range(4)] + [(1, other)]
    ids, m = pg.clean_references(*build(rows))
    assert ids == [1, 1, 1, 1, 1] and m.shape[0] == 5
    assert not any(float(v @ other) > 0.5 for v in m)


def test_a_reference_that_is_really_another_performer_is_dropped():
    a, b = unit(3), unit(4)
    rows = [(1, a)] + [(1, unit(20 + i, a, 0.02)) for i in range(3)] + [(2, b)] + [(2, unit(30 + i, b, 0.02)) for i in range(3)] + [(2, unit(40, a, 0.02))]
    ids, m = pg.clean_references(*build(rows))
    assert ids.count(1) == 4 and ids.count(2) == 4
    kept_b = [v for p, v in zip(ids, m) if p == 2]
    assert all(float(v @ a) < 0.5 for v in kept_b)


def test_one_reference_or_two_that_disagree_are_all_kept():
    a, b = unit(5), unit(6)
    ids, m = pg.clean_references(*build([(1, a), (2, unit(7)), (2, unit(8))]))
    assert ids.count(1) == 1 and ids.count(2) == 2
    ids, m = pg.clean_references(*build([(3, a), (3, b)]))
    assert ids == [3, 3]


def test_faces_the_person_confirmed_are_never_dropped():
    a = unit(11)
    rows = [(1, unit(60 + i, a, 0.02)) for i in range(4)] + [(1, unit(99))]
    ids, m = pg.clean_references(*build(rows), protect_from=4)
    assert ids == [1] * 5


def test_consistent_references_are_all_kept():
    a = unit(9)
    rows = [(1, unit(50 + i, a, 0.02)) for i in range(5)]
    ids, m = pg.clean_references(*build(rows))
    assert ids == [1] * 5
    assert pg.LAST_CLEAN["dropped"] == 0
