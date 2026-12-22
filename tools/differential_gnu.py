"""@param argv: command-line arguments; see --help. Differential test vs native tools."""

import argparse
import os
import random
import re
import select
import signal
import shlex
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

GREP_CASES = [
    ["grep", "hello", "bin.dat"],
    ["grep", "-I", "hello", "bin.dat"],
    ["grep", "-a", "hello", "bin.dat"],
    ["grep", "--binary-files=without-match", "hello", "bin.dat"],
    ["grep", "--binary-files=text", "hello", "bin.dat"],
    ["grep", "--binary-files=binary", "hello", "bin.dat"],
    ["grep", "--binary-files=zzz", "hello", "bin.dat"],
    ["grep", "-I", "-c", "hello", "bin.dat"],
    ["grep", "-c", "hello", "bin.dat"],
    ["grep", "-l", "hello", "bin.dat"],
    ["grep", "-I", "-l", "hello", "bin.dat"],
    ["grep", "-L", "hello", "bin.dat"],
    ["grep", "-I", "-L", "hello", "bin.dat"],
    ["grep", "-q", "hello", "bin.dat"],
    ["grep", "-I", "-q", "hello", "bin.dat"],
    ["grep", "-v", "hello", "bin.dat"],
    ["grep", "-I", "-v", "hello", "bin.dat"],
    ["grep", "-I", "hello", "txt.txt"],
    ["grep", "-b", "hello", "txt.txt"],
    ["grep", "-bn", "hello", "txt.txt"],
    ["grep", "-bo", "hello", "txt.txt"],
    ["grep", "-b", "-B1", "hello x", "txt.txt"],
    ["grep", "--label=LBL", "-H", "hello", "-"],
    ["grep", "-I", "-H", "hello", "bin.dat", "txt.txt"],
    ["grep", "-U", "hello", "txt.txt"],
    ["grep", "--binary", "hello", "txt.txt"],
    ["grep", "-d", "skip", "hello", "tree"],
    ["grep", "-d", "read", "hello", "tree"],
    ["grep", "-d", "recurse", "hello", "tree/sub"],
    ["grep", "--directories=skip", "hello", "tree", "txt.txt"],
    ["grep", "-d", "foo", "hello", "txt.txt"],
    ["grep", "-d", "r", "hello", "tree"],
    ["grep", "--line-buffered", "hello", "txt.txt"],
    ["grep", "-V", "--bogus"],
    ["grep", "-V", "-d", "foo", "x", "txt.txt"],
    ["grep", "hello", "big.dat"],
    ["grep", "-I", "hello", "big.dat"],
    ["grep", "-c", "--devices=skip", "hello", "/dev/null"],
    ["grep", "--devices=skip", "hello", "txt.txt"],
    ["grep", "-D", "skip", "hello", "/dev/null"],
    ["grep", "-Dskip", "hello", "txt.txt"],
    ["grep", "-D", "foo", "hello", "txt.txt"],
    ["grep", "--extended", "hello", "txt.txt"],
    ["grep", "--fixed", "hello", "txt.txt"],
    ["grep", "--colo", "hello", "txt.txt"],
    ["grep", "-m", "-1", "hello", "txt.txt"],
    ["grep", "-m", "1 ", "hello", "txt.txt"],
    ["grep", "--exclude-", "hello", "txt.txt"],
    ["grep", "-T", "hello", "txt.txt"],
    ["grep", "-Z", "-l", "hello", "txt.txt"],
    ["grep", "-m0", "-c", "hello", "txt.txt"],
    ["grep", "-v", "hello", "bin.dat"],
    ["grep", "-T", "-H", "hello", "txt.txt"],
    ["grep", "-v", "-c", "hello", "bin.dat"],
    ["grep", "--exclude-f=missing", "--help"],
    ["grep", "-z", "hello", "txt.txt"],
    ["grep", "-T", "-n", "hello", "txt.txt"],
    ["grep", "--exclude-from=missing", "--bogus"],
]
JQ_CASES = [
    ["jq", "-r", ".a", "in.json"],
    ["jq", "-f", "f.jq", "in.json"],
    ["jq", "--from-file", "f.jq", "in.json"],
    ["jq", "-f", "missing.jq", "in.json"],
    ["jq", ".", "-f", "f.jq", "in.json"],
    ["jq", "-f", "f.jq", "-f", "in.json", "in.json"],
    ["jq", "--bogus", "--version"],
    ["jq", "-ff", "f.jq", "in.json"],
    ["jq", "-f", "-", "in.json"],
    ["jq", "--indent", "-1", ".", "in.json"],
    ["jq", "--indent", "8", ".", "in.json"],
    ["jq", "--indent", " 3", ".", "in.json"],
    ["jq", ".", "missing"],
    ["jq", ".", "tree"],
    ["jq", ".", "in.json", "missing"],
    ["jq", ".", "missing", "in.json"],
    ["jq", ".", "tree", "in.json"],
    ["jq", "-n", ".", "missing"],
    ["jq", "-s", ".", "missing", "in.json"],
    ["jq", "--indent", "99999999999999999999999999", ".", "in.json"],
    ["jq", "--indent", "-9223372036854775809", ".", "in.json"],
    ["jq", "--indent", "0", ".", "in.json"],
    ["jq", "-c", "--indent", "3", ".", "in.json"],
    ["jq", ".", "in.json", "tree"],
    ["jq", "-s", ".", "tree"],
    ["jq", ".", "missing", "bad.json"],
    ["jq", ".", "bad.json", "missing"],
    ["jq", "-s", ".", "in.json", "bad.json"],
    ["jq", "-c", "--tab", ".", "in.json"],
    ["jq", ".", "tree", "tree"],
    ["jq", ".", "missing", "tree"],
    ["jq", "-R", "-s", ".", "tree"],
    ["jq", "-s", ".", "tree"],
    ["jq", ".", "tree", "tree"],
    ["jq", "-R", "-s", ".", "in.json", "in.json"],
    ["jq", "-a", "-c", ".", "uni.json"],
    ["jq", "-ac", ".", "uni.json"],
    ["jq", "-ar", ".a", "uni.json"],
    ["jq", "--ascii-output", ".", "uni.json"],
    ["jq", "--raw-output0", ".a", "uni.json"],
    ["jq", "--raw-output0", "-c", ".", "uni.json"],
    ["jq", "-j", "--raw-output0", ".a", "uni.json"],
    ["jq", "-a", "--raw-output0", "-c", ".", "uni.json"],
    ["jq", "--unbuffered", "-c", ".", "uni.json"],
    ["jq", "-n", "$ARGS", "--args", "a", "b"],
    ["jq", "-n", "$ARGS"],
    ["jq", "$ARGS", "in.json"],
    ["jq", "-n", "--arg", "x", "1", "--argjson", "y", "2", "$ARGS", "--args", "a"],
    ["jq", "-n", "$ARGS.positional", "--args", "--", "-x", "--help"],
    ["jq", "-n", "$ARGS", "--jsonargs", "1", '"a"', "true", "[1]"],
    ["jq", "-n", "$ARGS", "--jsonargs", "notjson"],
    ["jq", "-n", "$ARGS", "--args", "a", "--arg", "x", "1", "b"],
    ["jq", "$ARGS.positional", "in.json", "--args", "z"],
    ["jq", "-n", "$ARGS", "--args", "-"],
    ["jq", "-n", "--arg", "ARGS", "x", "$ARGS"],
    ["jq", "--args", "-n", "$ARGS", "a"],
    ["jq", "-n", "$ARGS", "--jsonargs", "1", "--args", "a", "2"],
    ["jq", "-n", "$ARGS", "--jsonargs", "-1"],
    ["jq", "-n", "$ARGS", "--args", "-1"],
    ["jq", "-n", "$ARGS", "--jsonargs", "-1.5"],
    ["jq", "-n", "$ARGS", "--args", "-.5", "-9x"],
    ["jq", "-n", "$ARGS", "--args", "-1", "--arg", "y", "z", "-2"],
    ["jq", "-n", "$ARGS", "--args", "-1", "-c", "-2"],
    ["jq", "-n", "$ARGS", "--args", "-1", "-x"],
    ["jq", "-n", "-1"],
    ["jq", "-n", "--args", "-1", "$ARGS"],
    ["jq", "-n", "$ARGS", "--args", "--", "-1", "-x"],
    ["jq", ".", "-1"],
    ["jq", "$ARGS", "in.json", "--args", "-1"],
    ["jq", "-n", "$ARGS", "--jsonargs", "-1x"],
    ["jq", "-n", "--arg", "x", "1", "--arg", "x", "2", "[$x,$ARGS]"],
    ["jq", "-c", ".", "loose.json"],
    ["jq", "-c", ".", "num.json"],
    ["jq", "-cn", "1e3"],
    ["jq", "-cn", ".5"],
    ["jq", "-cn", "-.5"],
    ["jq", "-cn", "01"],
    ["jq", "-cn", "1."],
    ["jq", "-cn", "[.5,01,1.]"],
    ["jq", "-cn", "--jsonargs", "$ARGS.positional", "--", "-.5", ".5", "01", "+1", "1.", "NaN", "Infinity", "-Infinity", "-1e3"],
    ["jq", "-cn", "--jsonargs", "$ARGS.positional", "--", "[01,.5]", '{"a":.5}'],
    ["jq", "-cn", "--argjson", "x", "-.5", "$x"],
    ["jq", "-cn", "--argjson", "x", "NaN", "$x|type"],
    ["jq", "-cn", "--argjson", "x", "Infinity", "$x"],
    ["jq", "-cn", "--argjson", "x", "-1e3", "$x"],
    ["jq", "-cn", "--argjson", "x", "1e", "$x"],
    ["jq", "-cn", "--jsonargs", "$ARGS", "--", "0x10"],
    ["jq", "-cn", "--jsonargs", "$ARGS", "--", "1e"],
    ["jq", "-cn", ".5+1"],
    ["jq", "-cn", "-.5+1"],
    ["jq", "-cn", "[.5+1]"],
    ["jq", "-cn", "1+.5"],
    ["jq", "-c", ".", "special.json"],
    ["jq", "-c", ".", "exp.json"],
    ["jq", "-c", ".", "adj.json"],
    ["jq", "-c", ".", "adj2.json"],
    ["jq", "-cn", "--argjson", "x", "1+.5", "$x"],
    ["jq", "-cn", "--argjson", "x", "1NaN", "$x"],
    ["jq", "-cn", "--argjson", "x", '{"a":NaN,"a":Infinity}', "$x"],
    ["jq", "-n", "--rawfile", "x", "txt.txt", "$x"],
    ["jq", "-n", "--slurpfile", "x", "vals.json", "$ARGS"],
    ["jq", "-cn", "--arg", "b", "1", "--rawfile", "a", "txt.txt", "--slurpfile", "c", "vals.json", "$ARGS"],
    ["jq", "-cn", "--rawfile", "x", "empty.txt", "--slurpfile", "y", "empty.txt", "[$x, $y]"],
    ["jq", "-n", "--rawfile", "x", "missing", "$x"],
    ["jq", "-n", "--slurpfile", "x", "missing", "$x"],
    ["jq", "-n", "--slurpfile", "x", "bad.json", "$x"],
    ["jq", "-n", "--slurpfile", "x", "partial.json", "$x"],
    ["jq", "-n", "--rawfile", "x", "tree", "$x"],
    ["jq", "-n", "--slurpfile", "x", "tree", "$x"],
    ["jq", "-n", "--rawfile", "x"],
    ["jq", "-n", "--slurpfile"],
    ["jq", "-cn", "--arg", "x", "first", "--rawfile", "x", "missing", "[$x, $ARGS]"],
    ["jq", "-cn", "--rawfile", "x", "txt.txt", "--argjson", "x", "notjson", "$x"],
    ["jq", "-cn", "--slurpfile", "x", "special.json", "$x"],
    ["jq", "-cn", "--rawfile", "ARGS", "txt.txt", "$ARGS"],
    ["jq", "-n", "--rawfile", "x", "-"],
    ["jq", "-cn", "[$x, $ARGS]", "--args", "a", "--rawfile", "x", "txt.txt", "b"],
    ["jq", "-n", "--rawfile", "x", "missing", "--bogus", "$x"],
    ["jq", "--rawfile", "x", "missing", "--help"],
    ["jq", "--rawfile", "x", "txt.txt", "$x", "in.json"],
    ["jq", "-cn", "--rawfile", "x", "bin.dat", "$x"],
    ["jq", "-n", "--rawfile", "x", "--", "$x"],
    ["jq", "-cn", "--rawfile", "-x", "txt.txt", "$ARGS"],
    ["jq", ".", "partial.json"],
    ["jq", "-n", "--slurpfile", "x", "token.json", "$x"],
    ["jq", "--seq", "-n", "1,2"],
    ["jq", "--seq", "-cn", '{a:[1,"x"],b:null}'],
    ["jq", "--seq", "-r", "-n", '1,"a",[1],null'],
    ["jq", "--seq", "-j", "-n", '"a",1,"b"'],
    ["jq", "--seq", "--raw-output0", "-n", '1,"a"'],
    ["jq", "--seq", "-acn", '"hé"'],
    ["jq", "--seq", "-ar", "-n", '"a",1'],
    ["jq", "--seq", "-Scn", "{b:1,a:2}"],
    ["jq", "--seq", "--tab", "-n", "{a:[1]}"],
    ["jq", "--seq", "--indent", "4", "-n", "{a:1}"],
    ["jq", "--seq", "-n", "$ARGS", "--args", "x", "y"],
    ["jq", "--seq", "-cn", "--rawfile", "x", "txt.txt", "--slurpfile", "y", "vals.json", "[$x,$y]"],
    ["jq", "--seq", "-e", "-n", "false"],
    ["jq", "--seq", "--seq", "-cn", "1"],
    ["jq", "--seq", "-c", ".", "seq.json"],
    ["jq", "--seq", ".", "seq.json"],
    ["jq", "--seq", "-r", ".", "seq.json"],
    ["jq", "--seq", "-s", "-c", ".", "seq.json"],
    ["jq", "--seq", "-c", ".", "seqplain.json"],
    ["jq", "--seq", "-c", ".", "empty.txt"],
    ["jq", "--seq", "-e", "-c", ".", "seqplain.json"],
    ["jq", "--seq", "-c", ".", "seqbad.json"],
    ["jq", "--seq", "-s", "-c", ".", "seqbad.json"],
    ["jq", "--seq", "-c", ".", "seqtrunc.json"],
    ["jq", "--seq", "-c", ".", "seqrec.json"],
    ["jq", "--seq", "-c", ".", "seqesc.json"],
    ["jq", "--seq", "-c", ".", "seqeof.json"],
    ["jq", "--seq", "-c", ".", "seqeof2.json"],
    ["jq", "--seq", "-c", ".", "seqeof3.json"],
    ["jq", "--seq", "-c", ".", "seqeof4.json"],
    ["jq", "--seq", "-c", ".", "seqeof5.json"],
    ["jq", "--seq", "-c", ".", "seq.json", "seqbad.json"],
    ["jq", "--seq", "-c", ".", "seq.json", "missing"],
    ["jq", "--seq", "-c", ".", "seq.json", "in.json"],
    ["jq", "--seq", "-c", ".", "in.json", "seq.json"],
    ["jq", "--seq", "-R", "-c", ".", "seq.json"],
    ["jq", "--seq", "-R", "-s", ".", "txt.txt"],
    ["jq", "--seq", "-c", ".", "seqnul.json"],
    ["jq", "--seq", "-c", ".", "sequtf8.json"],
    ["jq", "--seq", "-c", '.,error("x")', "seqrun.json"],
    ["jq", "--seq", "-c", '.,error("x")', "seqrun2.json"],
    ["jq", "--seq", "-c", ".,halt", "seqrun.json"],
    ["jq", "--seq", "-c", ".,halt", "seqrun2.json"],
    ["jq", "--seq", "-c", 'if .==6 then error("x") else . end', "seqrun3.json"],
    ["jq", "--seq", "-c", "error(1)", "seqrun.json"],
    ["jq", "--seq", "-c", "halt_error", "seqrun2.json"],
    ["jq", "--seq", "-c", "halt_error(3)", "seqrun2.json"],
    ["jq", "--seq", "-c", "halt_error", "seqhaltstr.json"],
    ["jq", "--seq", "-c", "halt_error", "seq.json"],
    ["jq", "--seq", "-c", ".,halt_error", "seqrun2.json"],
    ["jq", "--seq", "-c", "halt_error", "seqrun.json"],
    ["jq", "--seq", "-c", 'halt_error("x")', "seqrun3.json"],
    ["jq", "-n", "6|halt_error"],
    ["jq", "-n", '"msg"|halt_error(0)'],
    ["jq", "-n", "null|halt_error"],
    ["jq", "-n", "{a:1}|halt_error"],
    ["jq", "-n", '[1,"x"]|halt_error(3)'],
    ["jq", "-n", "true|halt_error"],
    ["jq", "-n", "6|halt_error(300)"],
    ["jq", "-n", "6|halt_error(-1)"],
    ["jq", "-n", "6|halt_error(2.9)"],
    ["jq", "-n", '6|halt_error("x")'],
    ["jq", "-n", "try (6|halt_error) catch ."],
    ["jq", "-c", ".,halt_error", "plainrun.json"],
    ["jq", "-n", "nan|halt_error"],
    ["jq", "-n", "infinite|halt_error"],
    ["jq", "-n", "(-infinite)|halt_error"],
    ["jq", "-n", "[nan,infinite,(-infinite)]|halt_error"],
    ["jq", "-n", "{a:nan,b:infinite}|halt_error"],
    ["jq", "-n", "[1,[nan]]|halt_error"],
    ["jq", "-n", "nan|halt_error(3)"],
    ["jq", "-n", "infinite|halt_error(3)"],
    ["jq", "-n", "6|halt_error(nan)"],
    ["jq", "-n", "6|halt_error(infinite)"],
    ["jq", "-n", "6|halt_error(-infinite)"],
    ["jq", "-n", '"msg"|halt_error(nan)'],
    ["jq", "-n", "null|halt_error(infinite)"],
    ["jq", "-n", 'nan|halt_error("x")'],
    ["jq", "-n", 'infinite|halt_error("x")'],
    ["jq", "-n", '(-infinite)|halt_error("x")'],
    ["jq", "-n", '"aaaaaaaaaaaa"|halt_error("x")'],
    ["jq", "-n", '"aaaaaaaaaaaaa"|halt_error("x")'],
    ["jq", "-n", "-S", "{b:nan,a:infinite}|halt_error"],
    ["jq", "-n", "-a", '"é"|halt_error'],
    ["jq", "--seq", "-c", "halt_error", "seqhaltnan.json"],
    ["jq", "--seq", "-c", "halt_error", "seqhaltinf.json"],
    ["jq", "--seq", "-c", "halt_error", "seqhaltnull.json"],
    ["jq", "--seq", "-c", "halt_error", "seqhaltnested.json"],
    ["jq", "--seq", "-c", "halt_error", "seqhaltbefore.json"],
    ["jq", "--seq", "-c", "halt_error", "seqhaltbefore2.json"],
    ["jq", "-C", ".", "in.json"],
    ["jq", "--color-output", "-c", ".", "in.json"],
    ["jq", "-M", ".", "in.json"],
    ["jq", "--monochrome-output", "-c", ".", "in.json"],
    ["jq", "-C", "-M", "-n", "1"],
    ["jq", "-M", "-C", "-n", "1"],
    ["jq", "-CM", "-n", "1"],
    ["jq", "-MC", "-n", "1"],
    ["jq", "-cC", ".", "in.json"],
    ["jq", "-Cc", ".", "in.json"],
    ["jq", "-C", "-n", '[null,false,true,1.5,"x",[],{}]'],
    ["jq", "-C", "-n", '{a:1,b:[true,null,"x",{c:2}]}'],
    ["jq", "-c", "-C", "-n", '{a:1,b:[true,null]}'],
    ["jq", "-C", "-n", '[[],{},[[]],{a:{}}]'],
    ["jq", "-C", "-S", "-n", "{b:1,a:2}"],
    ["jq", "-C", "--tab", "-n", "{a:[1]}"],
    ["jq", "-C", "--indent", "4", "-n", "{a:[1]}"],
    ["jq", "-C", "--indent", "0", "-n", "{a:[1]}"],
    ["jq", "-C", "--indent", "-1", "-n", "{a:1}"],
    ["jq", "-C", "-r", "-n", '"x",1,[1]'],
    ["jq", "-C", "-j", "-n", '"x",1'],
    ["jq", "-C", "--raw-output0", "-n", '"x",1'],
    ["jq", "-C", "-a", ".", "uni.json"],
    ["jq", "-C", "-a", "-r", "-n", '"x"'],
    ["jq", "-C", "-a", "-j", "-n", '"x"'],
    ["jq", "--seq", "-C", "-c", ".", "seq.json"],
    ["jq", "--seq", "-C", "-r", ".", "seq.json"],
    ["jq", "-C", "-s", "-c", ".", "vals.json"],
    ["jq", "-C", "-R", "-c", ".", "txt.txt"],
    ["jq", "-C", "-R", "-s", ".", "txt.txt"],
    ["jq", "-C", "-e", "-n", "false"],
    ["jq", "-C", "-n", "{a:1}|halt_error"],
    ["jq", "-C", "-n", '"msg"|halt_error'],
    ["jq", "-C", "-n", "null|halt_error"],
    ["jq", "-C", "-n", "{a:1}|error"],
    ["jq", "-C", ".", "bad.json"],
    ["jq", "-C", "-n", "{a:1}|debug"],
    ["jq", "-M", "-n", "1|debug"],
    ["jq", "-n", "1|debug"],
    ["jq", "-C", "-S", "-n", "{b:1,a:2}|debug"],
    ["jq", "-C", "-a", "-n", '"é"|debug'],
    ["jq", "-C", "-n", "nan|debug"],
    ["jq", "-C", "-n", "{a:1}|stderr"],
    ["jq", "-C", "-n", '"x"|stderr'],
    ["jq", "-n", "{b:1,a:2}|stderr"],
    ["jq", "-C", "-n", "nan"],
    ["jq", "-C", "-n", "infinite"],
    ["jq", "-C", "-n", "[nan,infinite,-infinite]"],
    ["jq", "-C", "-n", "1,halt,2"],
    ["jq", "-C", "-n", "1|debug,2|debug"],
    ["jq", "-n", "(1|debug|empty),2"],
    ["jq", "-n", "limit(3; range(20)|debug|empty),99"],
    ["jq", "-n", "limit(0; 1|debug),99"],
    ["jq", "-n", "first(range(100)|debug)"],
    ["jq", "-n", "[limit(3; range(100)|debug)]"],
    ["jq", "-n", 'try (1|debug|error("x")) catch .'],
    ["jq", "-n", '(1|debug|error("x")),2'],
    ["jq", "-n", "(1|debug),halt,2"],
    ["jq", "-n", '"m"|debug|halt_error(3)'],
    ["jq", "-n", '("a"|stderr),("b"|stderr),1'],
    ["jq", "-C", "-n", '("x"|stderr),({a:1}|debug)'],
    ["jq", "--seq", "-c", "-n", "1|debug,2"],
    ["jq", "-r", "-n", '("s"|debug),("t"|stderr)'],
    ["jq", "-e", "-n", "(false|debug)"],
    ["jq", "-n", "foreach range(3) as $i (0; .+$i; debug)"],
    ["jq", "-c", ".|debug", "vals.json"],
    ["jq", "-s", "-c", ".[]|debug", "vals.json"],
    ["jq", "-R", "-c", ".|debug", "txt.txt"],
    ["jq", "-n", "(range(5)|stderr|empty),99"],
]
JQ_STREAM_CASES = [
    ["jq", "--seq", "--stream-errors", "-c", ".", "seq.json"],
    ["jq", "--seq", "--stream-errors", ".", "seq.json"],
    ["jq", "--seq", "--stream-errors", "-s", "-c", ".", "seqbad.json"],
    ["jq", "--seq", "--stream-errors", "-c", ".", "seqbad.json"],
    ["jq", "--seq", "--stream-errors", "-c", ".", "seqtrunc.json"],
    ["jq", "--seq", "--stream-errors", "-c", ".", "seqrec.json"],
    ["jq", "--seq", "--stream-errors", "-c", ".", "seqesc.json"],
    ["jq", "--seq", "--stream-errors", "-c", ".", "seqeof.json"],
    ["jq", "--seq", "--stream-errors", "-c", ".", "seqeof2.json"],
    ["jq", "--seq", "--stream-errors", "-c", ".", "seqeof3.json"],
    ["jq", "--seq", "--stream-errors", "-c", ".", "seqeof4.json"],
    ["jq", "--seq", "--stream-errors", "-c", ".", "seqplain.json"],
    ["jq", "--seq", "--stream-errors", "-c", ".", "empty.txt"],
    ["jq", "--seq", "--stream-errors", "-c", ".", "seqnul.json"],
    ["jq", "--seq", "--stream-errors", "-c", ".", "sequtf8.json"],
    ["jq", "--seq", "--stream-errors", "-n", "-c", "[inputs]", "seqbad.json"],
    ["jq", "--seq", "--stream-errors", "-c", "[input_filename,input_line_number,.]", "seq.json", "seqbad.json"],
    ["jq", "--seq", "--stream-errors", "-c", ".", "seq.json", "missing", "seqbad.json"],
    ["jq", "--seq", "--stream-errors", "-c", ".", "seq.json", "tree", "seqbad.json"],
    ["jq", "--seq", "--stream-errors", "-c", 'if (.[0]|type)=="string" then error("x") else . end', "seqbad.json"],
]
JQ_ENV_CASES = [
    ({"JQ_COLORS": "1:2:3:4:5:6:7:8"}, ["jq", "-C", "-n", '{k:[null,false,true,1,"s"]}']),
    ({"JQ_COLORS": "1;31"}, ["jq", "-C", "-n", "[null,true]"]),
    ({"JQ_COLORS": "::"}, ["jq", "-C", "-n", "[null,false,true]"]),
    ({"JQ_COLORS": "1::3"}, ["jq", "-C", "-n", "[null,false,true]"]),
    ({"JQ_COLORS": ""}, ["jq", "-C", "-n", "null"]),
    ({"JQ_COLORS": "bad"}, ["jq", "-C", "-n", "1"]),
    ({"JQ_COLORS": "bad"}, ["jq", "-n", "1"]),
    ({"JQ_COLORS": "bad"}, ["jq", "-M", "-n", "1"]),
    ({"JQ_COLORS": "1:2:3:4:5:6:7:8:bad"}, ["jq", "-C", "-n", "null"]),
    ({"JQ_COLORS": "9999999999999"}, ["jq", "-C", "-n", "null"]),
    ({"JQ_COLORS": "38;5;196"}, ["jq", "-C", "-n", "null"]),
    ({"JQ_COLORS": "38;2;255;255;255"}, ["jq", "-C", "-n", "null"]),
    ({"JQ_COLORS": "9" * 32}, ["jq", "-C", "-n", "null"]),
    ({"JQ_COLORS": "9" * 33}, ["jq", "-C", "-n", "null"]),
    ({"JQ_COLORS": "9" * 100}, ["jq", "-C", "-n", "null"]),
    ({"JQ_COLORS": "9" * 1024}, ["jq", "-C", "-n", "null"]),
    ({"JQ_COLORS": "9" * 1025}, ["jq", "-C", "-n", "null"]),
    ({"JQ_COLORS": "bad"}, ["jq", "-C", "-n", "error"]),
    ({"NO_COLOR": "1"}, ["jq", "-C", "-n", "1"]),
    ({"NO_COLOR": "1"}, ["jq", "-n", "1"]),
    ({"NO_COLOR": ""}, ["jq", "-C", "-n", "1"]),
    ({"TERM": "dumb"}, ["jq", "-C", "-n", "1"]),
    ({"JQ_COLORS": "1:2:3:4:5:6:7:8"}, ["jq", "-C", "-n", "1|debug"]),
]
FOLDER_CASES = [
    (["jq", ".", "in.json", "tree"], 2, b'{\n  "a": 1\n}\n', b"jq: error: Is a directory\n"),
    (["jq", "--seq", "--stream-errors", "-c", ".", "tree"], 2, b'\x1e["Unfinished abandoned text at EOF at line 1, column 0",[]]\n', b"jq: error: Is a directory\n"),
]
YQ_COLOR_CASES = [
    (["yq", "-C", "-c", ".", "doc.yaml"], 0, b'\x1b[1;39m{\x1b[0m\x1b[1;34m"a"\x1b[0m\x1b[1;39m:\x1b[0m\x1b[0;39m1\x1b[0m\x1b[1;39m,\x1b[0m\x1b[1;34m"name"\x1b[0m\x1b[1;39m:\x1b[0m\x1b[0;32m"x"\x1b[0m\x1b[1;39m}\x1b[0m\n', b""),
    (["yq", "-C", "-y", ".", "doc.yaml"], 0, b"a: 1\nname: x\n", b""),
    (["yq", "-M", "-c", ".", "doc.yaml"], 0, b'{"a":1,"name":"x"}\n', b""),
    (["yq", "-C", "-r", ".name", "doc.yaml"], 0, b"x\n", b""),
    (["yq", "--seq", "-C", "-c", ".name", "doc.yaml"], 0, b'\x1e\x1b[0;32m"x"\x1b[0m\n', b""),
]
REDACT_CASES = [
    (["jq", "-n", '{password:"hunter2secret"}|stderr'], 0, b'{\n  "password": "[redacted]"\n}\n', b'{"password":"[redacted]"}'),
    (["jq", "-n", '{password:"hunter2secret"}|debug'], 0, b'{\n  "password": "[redacted]"\n}\n', b'["DEBUG:",{"password":"[redacted]"}]\n'),
    (["jq", "-C", "-n", '{password:"hunter2secret"}'], 0, b'\x1b[1;39m{\x1b[0m\n  \x1b[1;34m"password"\x1b[0m\x1b[1;39m:\x1b[0m \x1b[0;32m"[redacted]"\x1b[0m\n\x1b[1;39m}\x1b[0m\n', b""),
]
YQ_SEQ_CASES = [
    (["yq", "--seq", "-c", ".", "doc.yaml"], 0, b'\x1e{"a":1,"name":"x"}\n', b""),
    (["yq", "--seq", "-y", ".", "doc.yaml"], 0, b"a: 1\nname: x\n", b""),
    (["yq", "--seq", "-r", ".name", "doc.yaml"], 0, b"x\n", b""),
    (["yq", "--seq", "-c", ".name", "doc.yaml"], 0, b'\x1e"x"\n', b""),
    (["yq", "--seq", "-R", "-c", ".", "txt.txt"], 0, b'\x1e"bye"\n\x1e"hello x"\n\x1e"hello y"\n', b""),
    (["yq", "--seq", "-R", "-s", "-c", ".", "txt.txt"], 0, b'\x1e"bye\\nhello x\\nhello y\\n"\n', b""),
    (["yq", "--seq", "-s", "-c", ".", "doc.yaml", "doc2.yaml"], 0, b'\x1e[{"a":1,"name":"x"},{"b":2}]\n', b""),
    (["yq", "--seq", "-c", "halt_error", "doc.yaml"], 5, b"", b'{"a":1,"name":"x"}\n'),
    (["yq", "--seq", "-c", ".name|halt_error", "doc.yaml"], 5, b"", b"x"),
    (["yq", "--seq", "-c", "nan|halt_error", "doc.yaml"], 5, b"", b"null\n"),
    (["yq", "--seq", "-c", "infinite|halt_error", "doc.yaml"], 5, b"", b"1.7976931348623157e+308\n"),
    (["yq", "--seq", "-c", "null|halt_error", "doc.yaml"], 5, b"", b""),
]
RG_CASES = [
    ["rg", "--max-depth", "1", "hello", "tree"],
    ["rg", "--max-depth=2", "hello", "tree"],
    ["rg", "--max-depth", "0", "hello", "tree"],
    ["rg", "--files", "--max-depth", "0", "tree"],
    ["rg", "-d", "1", "hello", "tree"],
    ["rg", "-d0", "hello", "tree"],
    ["rg", "-n", "hello", "tree"],
    ["rg", "-a", "hello", "bin.dat"],
    ["rg", "--text", "hello", "bin.dat"],
    ["rg", "--text=false", "hello", "bin.dat"],
    ["rg", "--no-text", "hello", "bin.dat"],
    ["rg", "hello", "bin.dat"],
    ["rg", "-c", "hello", "bin.dat"],
    ["rg", "-l", "hello", "bin.dat"],
    ["rg", "--files-without-match", "hello", "bin.dat"],
    ["rg", "--version=x"],
    ["rg", "--max-depth", "abc", "hello", "tree"],
    ["rg", "-q", "hello", "bin.dat"],
    ["rg", "-d=1", "hello", "tree"],
    ["rg", "hello", "-"],
    ["rg", "hello", "big.dat"],
    ["rg", "hello", "treebin"],
    ["rg", "-e=", "txt.txt"],
    ["rg", "-d=", "hello", "tree"],
    ["rg", "-m0", "--files-without-match", "hello", "txt.txt"],
    ["rg", "--bogus=x", "hello"],
    ["rg", "-t", "bogus", "hello", "txt.txt"],
    ["rg", "-j=", "hello", "txt.txt"],
    ["rg", "-g=", "hello", "tree"],
    ["rg", "-m=", "hello", "txt.txt"],
    ["rg", "-m0", "--files-without-match", "hello", "treebin"],
    ["rg", "hello", "treebin2"],
    ["rg", "-v", "hello", "treebin2"],
    ["rg", "--iglob=", "hello", "tree"],
    ["rg", "--type-list", "-c"],
    ["rg", "--no-hidden", "--no-invert-match", "hello", "txt.txt"],
    ["rg", "--color", "bogus", "hello", "txt.txt"],
    ["rg", "--sort", "bogus", "hello", "tree"],
    ["rg", "--files", "-q", "tree"],
    ["rg", "-q", "--files", "tree"],
    ["rg", "-l", "hello", "treebin"],
    ["rg", "-m1", "hello", "treebin"],
    ["rg", "-c", "-q", "hello", "txt.txt"],
    ["rg", "--colors", "path:fg:boguscolor", "hello", "txt.txt"],
    ["rg", "--colors", "path:fg:300", "hello", "txt.txt"],
    ["rg", "--colors", "path:bg:0xgg", "hello", "txt.txt"],
    ["rg", "--colors", "path:fg:1,2", "hello", "txt.txt"],
    ["rg", "--colors", "path:fg:1,2,300", "hello", "txt.txt"],
    ["rg", "--colors", "path:fg:", "hello", "txt.txt"],
    ["rg", "--colors", "path:style:loud", "hello", "txt.txt"],
    ["rg", "--colors", "file:fg:red", "hello", "txt.txt"],
    ["rg", "--colors", "path:ink:red", "hello", "txt.txt"],
    ["rg", "--colors", "path", "hello", "txt.txt"],
    ["rg", "--colors", "path:fg", "hello", "txt.txt"],
    ["rg", "--colors", "path:NONE", "hello", "txt.txt"],
    ["rg", "--colors", "PATH:FG:Red", "hello", "txt.txt"],
    ["rg", "--c", "hello", "txt.txt"],
    ["rg", "-q", "-c", "hello", "missing"],
]
AWK_CASES = [
    ["awk", "{print $1, $2}", "awk.txt"],
    ["awk", "{s += $2} END {print s}", "awk.txt"],
    ["awk", "-F,", "{print $2}", "awk.csv"],
    ["awk", 'BEGIN {OFS = "-"} {print NR, NF, $0}', "awk.txt"],
    ["awk", '$1 == "a" {c++} END {print c + 0}', "awk.txt"],
    ["awk", "{print substr($1, 1, 1), length($0)}", "awk.txt"],
    ["awk", 'BEGIN {printf "%d %.1f %s\n", 7, 2.5, "x"}'],
    ["awk", '{a[$1] += $2} END {print a["a"], a["b"]}', "awk.txt"],
    ["awk", "-v", "x=5", "BEGIN {print x + 1}"],
    ["awk", "NR == 2 {print}", "awk.txt"],
    ["awk", "{print toupper($1)}", "awk.txt"],
    ["awk", "{print $2}", "-"],
]
VERSION_CASES = [
    ["grep", "-V"],
    ["grep", "--version"],
    ["jq", "--version"],
    ["jq", "-V"],
    ["rg", "--version"],
    ["rg", "-V"],
]
ORDER_CASES = [
    (["grep", "--help", "--version"], "grep (lajush)"),
    (["jq", "--version", "--bogus"], "jq (lajush)"),
    (["jq", "-hV"], "Usage"),
    (["rg", "-hV"], "rg (lajush)"),
    (["rg", "-Vh"], "Usage"),
    (["grep", "--color=zzz", "hello", "txt.txt"], "Usage"),
    (["rg", "--type-list", "--version"], "rg (lajush)"),
    (["rg", "--help", "--type-list"], "Usage"),
    (["rg", "--version", "--type-list"], "rg (lajush)"),
]
HELP_CASES = [
    ["grep", "--help"],
    ["jq", "--help"],
    ["jq", "-h"],
    ["rg", "--help"],
    ["rg", "-h"],
]


def fixtures(folder):
    """@param folder: fixture folder to fill."""
    Path(folder, "bin.dat").write_bytes(b"hello\x00world\nhello again\nbye\n")
    Path(folder, "txt.txt").write_bytes(b"bye\nhello x\nhello y\n")
    Path(folder, "in.json").write_text('{"a": 1}\n')
    Path(folder, "f.jq").write_text(".a\n")
    Path(folder, "tree").mkdir()
    Path(folder, "tree", "top.txt").write_text("hello top\n")
    Path(folder, "tree", "sub").mkdir()
    Path(folder, "tree", "sub", "deep.txt").write_text("hello deep\n")
    big = b"hello first\n" + b"x" * 202000 + b"\nhello\x00nul\nhello last\n"
    Path(folder, "big.dat").write_bytes(big)
    Path(folder, "treebin").mkdir()
    Path(folder, "treebin", "big.dat").write_bytes(big)
    Path(folder, "treebin2").mkdir()
    Path(folder, "treebin2", "big.dat").write_bytes(b"bye first\n" + b"x" * 202000 + b"\nhello\x00nul\nhello last\n")
    Path(folder, "bad.json").write_text("x\n")
    Path(folder, "loose.json").write_text("[01, .5, 1., +1, NaN, Infinity, -Infinity]\n")
    Path(folder, "num.json").write_text("-1e3\n")
    Path(folder, "special.json").write_text('{"b":NaN,"a":Infinity}\n{"a":NaN,"a":Infinity,"b":NaN}\n')
    Path(folder, "exp.json").write_text("1e-9999999999\n0e-9999999999\n12e-1147483647\n")
    Path(folder, "adj.json").write_text("[1+.5]\n")
    Path(folder, "adj2.json").write_text("1NaN")
    Path(folder, "awk.txt").write_text("a 1 x\nb 2 y\na 3 z\n")
    Path(folder, "awk.csv").write_text("a,1\nb,2\n")
    Path(folder, "vals.json").write_text('1\n{"a": 2}\n"x"\n')
    Path(folder, "empty.txt").write_text("")
    Path(folder, "partial.json").write_text("1 2 garbage")
    Path(folder, "token.json").write_text("garbage more")
    Path(folder, "seq.json").write_bytes(b'\x1e{"a":1}\n\x1e[1,"x"]\n\x1e"hi"\n\x1enull\n\x1etrue\n')
    Path(folder, "seqplain.json").write_bytes(b'{"a":1}\n{"b":2}\n')
    Path(folder, "seqbad.json").write_bytes(b'\x1e{"a":}\n\x1e2\n\x1ebad\nmore\n\x1e3\n')
    Path(folder, "seqtrunc.json").write_bytes(b'\x1e[1,\n\x1e2\n\x1e"abc\n\x1e3\n\x1e1\x1e4\n')
    Path(folder, "seqrec.json").write_bytes(b'\x1e1 2 bad 3\n\x1e} 4\n\x1e[1,,2]\n\x1e5\n')
    Path(folder, "seqesc.json").write_bytes(b'\x1e"a\\x" 3\n\x1e{"a":1 "b":2}\n\x1e6\n')
    Path(folder, "seqeof.json").write_bytes(b'\x1e{"a":')
    Path(folder, "seqeof2.json").write_bytes(b'\x1e"abc')
    Path(folder, "seqeof3.json").write_bytes(b'\x1etru')
    Path(folder, "seqeof4.json").write_bytes(b'\x1e1')
    Path(folder, "seqeof5.json").write_bytes(b'\x1etrue')
    Path(folder, "seqnul.json").write_bytes(b"\x1e1\x002\n\x1e[1\x00,2]\n\x1e1\x00 2\n")
    Path(folder, "sequtf8.json").write_bytes(b'\x1e"\\udc00"\n\x1e{"k\\udfff":1}\n\x1e"a\xffb"\n\x1e"\xc3("\n\x1e"\xed\xa0\x80"\n\x1e"\xc0\xaf"\n\x1e"\xe2\x82"\n\x1e"\xf0\x9f("\n\x1e"\\ud83d\\ude00"\n\x1e"\xe2\x82("\n\x1e"\xf5\x80\x80\x80"\n\x1e["\xff","\\udc00"]\n\x1e"\\\\udc00"\n\x1e"\xe2\\n"\n\x1e"\xf0\x9f\\n"\n\x1e"\xf0\\u00e9"\n\x1e"\xf0\\na"\n\x1e"\xf0\\nab"\n\x1e"\xe2\\u00e9"\n\x1e"\xc2\\n"\n\x1e"\xf0\\udc00"\n\x1e"\xf0\\u0041"\n\x1e"\xf0\\u0800"\n\x1e"\xf0\\ud83d\\ude00"\n\x1e"\xe2\\\\"\n')
    Path(folder, "seqrun.json").write_bytes(b"\x1ebad\n\x1e6\n")
    Path(folder, "seqrun2.json").write_bytes(b"\x1e6\n\x1ebad\n")
    Path(folder, "seqrun3.json").write_bytes(b"\x1e6\n\x1e7\n\x1ebad\n\x1e8\n")
    Path(folder, "plainrun.json").write_bytes(b"6\n7\nbad\n8\n")
    Path(folder, "seqmany.json").write_bytes(b"\x1ebad\n" * 250000 + b"\x1e6\n")
    Path(folder, "seqhaltstr.json").write_bytes(b'\x1e"msg"\n\x1ebad\n')
    Path(folder, "seqhaltnan.json").write_bytes(b"\x1eNaN\n\x1ebad\n")
    Path(folder, "seqhaltinf.json").write_bytes(b"\x1eInfinity\n")
    Path(folder, "seqhaltnull.json").write_bytes(b"\x1enull\n\x1ebad\n")
    Path(folder, "seqhaltnested.json").write_bytes(b"\x1e[NaN,Infinity]\n")
    Path(folder, "seqhaltbefore.json").write_bytes(b"\x1ebad\n\x1eNaN\n")
    Path(folder, "seqhaltbefore2.json").write_bytes(b"\x1ebad\n\x1eInfinity\n\x1ebad2\n")
    Path(folder, "doc.yaml").write_text("a: 1\nname: x\n")
    Path(folder, "doc2.yaml").write_text("b: 2\n")
    Path(folder, "uni.json").write_bytes('{"a":"héllo😀","b":[1,true,null]}\n'.encode())


def run(argv, cwd, stdin=b""):
    """@param argv: command. @param cwd: folder. @param stdin: input bytes. @returns (status, stdout, stderr)."""
    done = subprocess.run(argv, cwd=cwd, input=stdin, capture_output=True, timeout=60)
    return done.returncode, done.stdout, done.stderr


def normalised(data):
    """@param data: output bytes. @returns bytes with locale quotes folded."""
    return data.replace("‘".encode(), b"'").replace("’".encode(), b"'")


def compare(lajush, argv, cwd, stdin=b"", sort_lines=False, normalise_location=False):
    """@param lajush: binary. @param argv: native command. @param cwd: folder. @param stdin: input. @param sort_lines: compare stdout as a line set. @param normalise_location: fold the runtime error location. @returns failure text or None."""
    native = run(argv, cwd, stdin)
    command = " ".join(shlex.quote(word) for word in argv)
    ours = run([lajush, "run", command], cwd, stdin)
    if native[0] != ours[0]:
        return f"{command}: status native {native[0]} vs lajush {ours[0]}"
    native_out = b"\n".join(sorted(normalised(native[1]).splitlines())) if sort_lines else normalised(native[1])
    ours_out = b"\n".join(sorted(normalised(ours[1]).splitlines())) if sort_lines else normalised(ours[1])
    if native_out != ours_out:
        return f"{command}: stdout native {native[1]!r} vs lajush {ours[1]!r}"
    native_err, ours_err = normalised(native[2]), normalised(ours[2])
    if normalise_location:
        native_err = re.sub(rb"error \(at [^)]*\):", b"error (at LOC):", native_err)
        ours_err = re.sub(rb"error \(at [^)]*\):", b"error (at LOC):", ours_err)
    if native_err != ours_err:
        return f"{command}: stderr native {native[2]!r} vs lajush {ours[2]!r}"
    return None


def compare_env(lajush, env, argv, cwd, native_tool=None, fold=None):
    """@param lajush: binary. @param env: environment. @param argv: native command. @param cwd: folder. @param native_tool: binary to run natively in place of argv[0]. @param fold: pattern whose matches in stdout are taken out of both. @returns failure text or None."""
    native_env = dict(os.environ)
    native_env.pop("JQ_COLORS", None)
    native_env.pop("NO_COLOR", None)
    native_env.update(env)
    done = subprocess.run([native_tool or argv[0], *argv[1:]], cwd=cwd, capture_output=True, timeout=60, env=native_env)
    native = done.returncode, done.stdout, done.stderr
    prefix = " ".join(f"{name}={shlex.quote(value)}" for name, value in env.items())
    command = prefix + " " + " ".join(shlex.quote(word) for word in argv)
    ours = run([lajush, "run", command], cwd)
    if native != ours and not (fold and folded(fold, native) == folded(fold, ours)):
        return f"{command}: native {native!r} vs lajush {ours!r}"
    return None


def folded(pattern, result):
    """@param pattern: what to take out of stdout. @param result: (status, stdout, stderr). @returns the result without it."""
    return result[0], pattern.sub(b"", result[1]), result[2]


STREAM_TOKENS = [
    b"\x1e", b"\x1e", b"[", b"]", b"{", b"}", b",", b":", b" ", b"\n", b"\t", b'"a"', b'"b"', b'""', b"1", b"-2.5", b"01",
    b"null", b"true", b"false", b"nan", b"n", b"nu", b'"x', b'"nu', b'"\\u00e9"', b'"\\udc00"', b'"\\u12\\"34"', b'"\\q"',
    b"\xef\xbb\xbf", b"\xc3", b"\xed\xa0\x80", b"x" * 4200, b" " * 4095,
]
STREAM_FILTERS = [
    ["."], ["-n", "."], ["-n", "[inputs]"], ["-s", "."], ["[.,input_line_number,input_filename]"], ["[.,input]"],
    ["-n", "[inputs,input_line_number,input_filename]"], ["-n", "[input,input_line_number,input]"],
    ["-s", "[.,inputs,input_line_number,input_filename]"], ["-n", "-s", "[inputs,input_line_number]"],
]


LONE_N = re.compile(rb"(?:^|[\s\x1e\[\]{},:\"\xbf])n(?=[\s\x1e\[\]{},:\"])")
NUMERIC = re.compile(rb"(?<=Invalid )numeric (?=literal)")


def stream_value(source, depth=0):
    """@param source: random source. @param depth: nesting so far. @returns JSON text, duplicate keys included."""
    roll = source.random()
    if depth > 3 or roll < 0.45:
        return source.choice([b"1", b'"s"', b"null", b"true", b"-3e2", b'""'])
    items = [stream_value(source, depth + 1) for _ in range(source.randrange(4))]
    if roll < 0.72:
        return b"[" + b",".join(items) + b"]"
    return b"{" + b",".join(source.choice([b'"a"', b'"b"']) + b":" + item for item in items) + b"}"


def stream_input(source):
    """@param source: random source. @returns records with up to two edits, or loose tokens."""
    if source.random() < 0.5:
        return b"\x1e" * source.randrange(2) + b"".join(source.choice(STREAM_TOKENS) for _ in range(source.randrange(1, 16)))
    text = b"".join(b"\x1e" + stream_value(source) + source.choice([b"\n", b" \n", b""]) for _ in range(source.randrange(1, 5)))
    for _ in range(source.randrange(3)):
        at = source.randrange(len(text) + 1)
        text = text[:at] + source.choice([b"", source.choice(STREAM_TOKENS)]) + text[at + source.randrange(2):]
    return text


def check_generated_streams(lajush, cwd, stream_jq, count=300):
    """@param lajush: binary. @param cwd: folder. @param stream_jq: native jq 1.7. @param count: generated inputs; jq 1.7 drops a last line without a newline, so each ends with one. @returns failure texts.
    For a word that is only `n`, jq 1.7 picks "Invalid literal" or "Invalid numeric literal" by the byte after it, which is whatever its memory held (jq 1.8 looks at the length first), so either will do there."""
    source = random.Random(1719)
    failures = []
    names = ["gen0.json", "gen1.json"]
    for index in range(count):
        files = names[:source.choice([1, 1, 1, 2])]
        for name in files:
            Path(cwd, name).write_bytes(stream_input(source) + (b"\n" if name == files[-1] else b""))
        if index % 5 == 0:
            files.insert(source.randrange(len(files) + 1), "missing.json")
        argv = ["jq", "--seq", "--stream-errors", "-c", *source.choice(STREAM_FILTERS), *files]
        inputs = [Path(cwd, name).read_bytes() for name in files if name in names]
        fold = NUMERIC if any(LONE_N.search(text) for text in inputs) else None
        failure = compare_env(lajush, {"LC_ALL": "C.UTF-8", "LANG": "C.UTF-8"}, argv, cwd, stream_jq, fold)
        if failure:
            failures.append(f"generated stream {index} {inputs!r}: {failure}")
    return failures


def check_exact(lajush, argv, cwd, status, stdout, stderr):
    """@param lajush: binary. @param argv: command. @param cwd: folder. @param status: wanted status. @param stdout: wanted stdout. @param stderr: wanted stderr. @returns failure text or None."""
    command = " ".join(shlex.quote(word) for word in argv)
    ours = run([lajush, "run", command], cwd)
    if ours != (status, stdout, stderr):
        return f"{command}: wanted {(status, stdout, stderr)!r} vs lajush {ours!r}"
    return None


def check_many_seq_errors(lajush, cwd):
    """@param lajush: binary. @param cwd: folder. @returns failure text or None."""
    native = run(["sh", "-c", "jq --seq -c . seqmany.json 2>native.err; echo status:$?; cksum < native.err"], cwd)
    ours = run([lajush, "run", "jq --seq -c . seqmany.json 2>ours.err; echo status:$?; cksum < ours.err"], cwd)
    if native != ours:
        return f"jq --seq many errors: native {native!r} vs lajush {ours!r}"
    return None


def check_many_seq_files(lajush, cwd):
    """@param lajush: binary. @param cwd: folder. @returns failure text or None."""
    folder = Path(cwd, "seqfiles")
    folder.mkdir()
    names = []
    for at in range(1000):
        name = f"seqfiles/f{at:04d}.json"
        names.append(name)
        first = at * 1000
        Path(cwd, name).write_bytes(b"".join(b"\x1e%d\n" % (first + n) for n in range(1000)))
    files = " ".join(names)
    filt = "'if .==999999 then error(\"x\") else . end'"
    native = run(["sh", "-c", f"jq --seq -c {filt} {files} >native.out 2>native.err; echo status:$?; cksum < native.out; cksum < native.err; cat native.err"], cwd)
    ours = run([lajush, "run", f"jq --seq -c {filt} {files} >ours.out 2>ours.err; echo status:$?; cksum < ours.out; cksum < ours.err; cat ours.err"], cwd)
    if native != ours:
        return f"jq --seq many files: native {native!r} vs lajush {ours!r}"
    return None


def check_side_effect_stream(lajush, cwd):
    """@param lajush: binary. @param cwd: folder. @returns failure text or None."""
    command = "jq -n '(range(100)|debug|empty), (limit(1; repeat(0)|empty)), 99'"
    proc = subprocess.Popen([lajush, "run", command], cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
    try:
        ready, _, _ = select.select([proc.stderr], [], [], 30)
        if not ready:
            return "jq debug stream: no side effect within 30s before a later output"
        chunk = os.read(proc.stderr.fileno(), 4096)
        if b"DEBUG" not in chunk:
            return f"jq debug stream: first stderr chunk {chunk!r} holds no debug line"
        if proc.poll() is not None:
            return "jq debug stream: process ended before the side effect was read"
        return None
    finally:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        proc.wait()


def check_side_effect_large(lajush, cwd):
    """@param lajush: binary. @param cwd: folder. @returns failure text or None."""
    filt = "'(limit(1; range(100000)|debug|empty), (range(50000)|stderr|empty), 99)'"
    script = f"jq -n {filt} >side.out 2>side.err; echo status:$?; cksum side.out side.err"
    native = run(["sh", "-c", script], cwd)
    ours = run([lajush, "run", script], cwd)
    if native != ours:
        return f"jq side effects large: native {native!r} vs lajush {ours!r}"
    return None


def check_side_effect_merged(lajush, cwd):
    """@param lajush: binary. @param cwd: folder. @returns failure text or None."""
    for script in [
        "jq -n '1,(2|debug),3' 2>&1",
        "jq --unbuffered -n '1,(2|debug),3' 2>&1",
        "jq -n '\"a\",(\"b\"|stderr),\"c\"' 2>&1",
        "jq -n '(1|debug),halt,2' 2>&1",
    ]:
        native = run(["sh", "-c", script], cwd)
        ours = run([lajush, "run", script], cwd)
        if native != ours:
            return f"jq side effects merged {script}: native {native!r} vs lajush {ours!r}"
    return None


def check_shape(lajush, argv, cwd, needle):
    """@param lajush: binary. @param argv: command. @param cwd: folder. @param needle: expected word. @returns failure text or None."""
    command = " ".join(shlex.quote(word) for word in argv)
    status, stdout, stderr = run([lajush, "run", command], cwd)
    if status != 0 or needle.encode() not in stdout:
        return f"{command}: status {status}, stdout {stdout!r}, stderr {stderr!r}"
    return None


def main(argv=None):
    """@param argv: arguments or None for sys.argv. @returns exit status."""
    parser = argparse.ArgumentParser(description="Differential test against native grep/jq/rg/awk")
    parser.add_argument("--lajush", required=True)
    parser.add_argument("--stream-jq", help="native jq 1.7 for the --seq --stream-errors cases, when the jq on PATH is newer")
    args = parser.parse_args(argv)
    lajush = str(Path(args.lajush).resolve())
    failures = []
    skipped = []
    with tempfile.TemporaryDirectory() as cwd:
        fixtures(cwd)
        groups = [("grep", GREP_CASES), ("jq", JQ_CASES), ("rg", RG_CASES), ("awk", AWK_CASES)]
        for tool, cases in groups:
            if shutil.which(tool) is None:
                skipped.append(tool)
                continue
            for case in cases:
                stdin = b"hello x\n" if case[-1] == "-" else b""
                failure = compare(lajush, case, cwd, stdin, sort_lines=(tool == "rg"))
                if failure:
                    failures.append(failure)
        failure = compare(lajush, ["jq", "-c", '.,error("x")', "plainrun.json"], cwd, normalise_location=True)
        if failure:
            failures.append(failure)
        stream_jq = str(Path(args.stream_jq).resolve()) if args.stream_jq else shutil.which("jq")
        if stream_jq is not None:
            version = run([stream_jq, "--version"], cwd)[1].decode().strip()
            if version in ("jq-1.7", "jq-1.7.1"):
                for argv in JQ_STREAM_CASES:
                    failure = compare_env(lajush, {"LC_ALL": "C.UTF-8", "LANG": "C.UTF-8"}, argv, cwd, stream_jq)
                    if failure:
                        failures.append(failure)
                failures.extend(check_generated_streams(lajush, cwd, stream_jq))
            elif args.stream_jq:
                failures.append(f"--stream-jq {stream_jq} is {version or 'unknown'}, not jq 1.7")
            else:
                print(f"SKIP jq stream differential: native {version or 'unknown'} is not jq 1.7")
        for env, argv in JQ_ENV_CASES:
            if shutil.which("jq") is not None:
                failure = compare_env(lajush, env, argv, cwd)
                if failure:
                    failures.append(failure)
        for argv, status, stdout, stderr in FOLDER_CASES + YQ_COLOR_CASES + REDACT_CASES:
            failure = check_exact(lajush, argv, cwd, status, stdout, stderr)
            if failure:
                failures.append(failure)
        for argv, status, stdout, stderr in YQ_SEQ_CASES:
            failure = check_exact(lajush, argv, cwd, status, stdout, stderr)
            if failure:
                failures.append(failure)
        if shutil.which("jq") is not None:
            failure = check_many_seq_errors(lajush, cwd)
            if failure:
                failures.append(failure)
            failure = check_many_seq_files(lajush, cwd)
            if failure:
                failures.append(failure)
            for check in (check_side_effect_stream, check_side_effect_large, check_side_effect_merged):
                failure = check(lajush, cwd)
                if failure:
                    failures.append(failure)
        for case in VERSION_CASES:
            failure = check_shape(lajush, case, cwd, case[0])
            if failure:
                failures.append(failure)
        for case in HELP_CASES:
            failure = check_shape(lajush, case, cwd, "Usage")
            if failure:
                failures.append(failure)
        for case, needle in ORDER_CASES:
            failure = check_shape(lajush, case, cwd, needle)
            if failure:
                failures.append(failure)
    for tool in skipped:
        print(f"SKIP native {tool} not installed; its cases were not compared")
    for failure in failures:
        print(f"FAIL {failure}")
    print(f"differential: {len(failures)} failures, skipped tools: {skipped or 'none'}")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
