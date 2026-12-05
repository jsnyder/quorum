import urllib.error

# TP: should match
try:
    do_something()
except:  # ruleid: bare-except-with-logic
    print("Error")

try:
    do_something()
except:  # ruleid: bare-except-with-logic
    logger.error("Failed")
    pass

try:
    do_something()
except:  # ruleid: bare-except-with-logic
    log()

# FP: should NOT match
try:
    do_something()
except:  # ok: bare-except-with-logic
    pass

try:
    do_something()
except Exception:  # ok: bare-except-with-logic
    print("Error")

try:
    do_something()
except ValueError:  # ok: bare-except-with-logic
    print("Error")

# FP: should NOT match -- every typed form (#712)
try:
    do_something()
except urllib.error.HTTPError:  # ok: bare-except-with-logic
    log()

try:
    do_something()
except (ValueError, KeyError):  # ok: bare-except-with-logic
    log()

try:
    do_something()
except LookupError as ex:  # ok: bare-except-with-logic
    log(ex)

try:
    do_something()
except (ValueError, KeyError) as ex:  # ok: bare-except-with-logic
    log(ex)

try:
    do_something()
except get_exception_type():  # ok: bare-except-with-logic
    log()
