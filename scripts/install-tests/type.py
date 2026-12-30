"""Runs a command at a terminal and types the answers, like whoever installs.

type.py COMMAND

The input has a question on a line and its answer on the next one, and so on: not
among the arguments, where the tests look for passwords. Each question is waited
for, in order, then its answer is typed with Enter. With the answer HANG UP the
terminal is closed, and this ends. What was on the screen goes to the output. It ends with the code of the command, or
with 99 if a question does not come, or if it asks something more.
"""

import os
import pty
import select
import sys
import time

script = sys.stdin.read().splitlines()
turns = list(zip(script[::2], script[1::2]))
pid, terminal = pty.fork()
if pid == 0:
    os.execvp("bash", ["bash", "-c", sys.argv[1]])
screen = b""
seen = 0
last = time.monotonic()
while True:
    ready, _, _ = select.select([terminal], [], [], 1)
    if ready:
        try:
            some = os.read(terminal, 65536)
        except OSError:
            break
        if not some:
            break
        screen += some
        last = time.monotonic()
        if turns and turns[0][0].encode() in screen[seen:]:
            seen = len(screen)
            answer = turns.pop(0)[1]
            if answer == "HANG UP":
                os.close(terminal)
                sys.exit(0)
            os.write(terminal, answer.encode() + b"\n")
    elif time.monotonic() - last > 150:
        sys.stdout.write(screen.decode(errors="replace").replace("\r", ""))
        print(f"\nNOTHING MORE HAPPENS; still to come: {turns}")
        os.kill(pid, 9)
        sys.exit(99)
sys.stdout.write(screen.decode(errors="replace").replace("\r", ""))
code = os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1])
if turns:
    print(f"\nNEVER ASKED: {turns}")
    sys.exit(99)
sys.exit(code if code >= 0 else 128 - code)
