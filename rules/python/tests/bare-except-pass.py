import urllib.error

# TP: should match -- a genuinely bare `except:` whose body is only `pass`
try:
    do_something()
except:  # ruleid: bare-except-pass
    pass

try:
    do_something()
except :  # ruleid: bare-except-pass
    pass

# FP: should NOT match -- every typed form (#712)
try:
    do_something()
except ValueError:  # ok: bare-except-pass
    pass

try:
    do_something()
except urllib.error.HTTPError:  # ok: bare-except-pass
    pass

try:
    do_something()
except (ValueError, KeyError):  # ok: bare-except-pass
    pass

try:
    do_something()
except ValueError as ex:  # ok: bare-except-pass
    pass

try:
    do_something()
except (ValueError, KeyError) as ex:  # ok: bare-except-pass
    pass

try:
    do_something()
except get_exception_type():  # ok: bare-except-pass
    pass

# FP: should NOT match -- the assert-raises idiom
try:
    parse("bad")
    raise AssertionError("parse should have raised")
except ValueError:  # ok: bare-except-pass
    pass

# FP: should NOT match -- bare, but the body does more than pass
try:
    do_something()
except:  # ok: bare-except-pass
    log("failed")
    pass
