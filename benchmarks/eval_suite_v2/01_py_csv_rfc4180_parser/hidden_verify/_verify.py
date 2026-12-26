import sys
from csv_parser import parse_csv

data = '\ufeffa,"b,c","d""e\nf"\r\n1,2,3\r\n'
assert parse_csv(data) == [["a", "b,c", 'd"e\nf'], ["1", "2", "3"]]
assert parse_csv("") == []
assert parse_csv("a,b\n1,2\n", strict=True) == [["a", "b"], ["1", "2"]]
try:
    parse_csv("a,b\n1\n", strict=True)
    sys.exit("expected ValueError for ragged row")
except ValueError:
    pass
print("OK")
