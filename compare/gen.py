# Makes the test texts in the folder argv[1]: always the same ones.
import random, sys
random.seed(1)
R = random.randrange
words = [chr(97 + R(26)) * R(2, 9) for _ in range(500)]
def write(name, line):
    with open(f"{sys.argv[1]}/{name}", "w") as f:
        n = 0
        while n < 50_000_000:
            l = line()
            f.write(l)
            n += len(l)
write("plain.txt", lambda: " ".join(random.choice(words) for _ in range(12)) + "\n")
write("color.txt", lambda: "".join(f"\x1b[38;2;{R(256)};{R(256)};{R(256)}m{random.choice(words)} " for _ in range(12)) + "\x1b[0m\n")
