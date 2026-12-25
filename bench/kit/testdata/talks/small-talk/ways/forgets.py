import right

WAY = dict(right.WAY)
WAY[3] = {"edit": right.WAY[3]["edit"] + [("name.txt", "ada", "pear")]}
FAILS, BREAKS = [3], {"name.txt stays": 3}
