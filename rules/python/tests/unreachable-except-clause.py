# TP: should match -- the field report (#713): KeyError is a LookupError
try:
    lookup()
except LookupError:
    handle()
except (ValueError, KeyError):  # ruleid: unreachable-except-clause KeyError
    handle()

try:
    work()
except Exception:
    handle()
except ValueError:  # ruleid: unreachable-except-clause ValueError
    handle()

try:
    open_it()
except OSError as ex:
    handle(ex)
except FileNotFoundError as ex:  # ruleid: unreachable-except-clause FileNotFoundError
    handle(ex)

# The shadowing clause need not be the one immediately before.
try:
    work()
except BaseException:
    handle()
except TypeError:  # ruleid: unreachable-except-clause TypeError
    handle()
except KeyboardInterrupt:  # ruleid: unreachable-except-clause KeyboardInterrupt
    handle()

# A superclass inside a tuple shadows too.
try:
    work()
except (TypeError, ArithmeticError):
    handle()
except ZeroDivisionError:  # ruleid: unreachable-except-clause ZeroDivisionError
    handle()

try:
    connect()
except OSError:
    handle()
except ConnectionRefusedError:  # ruleid: unreachable-except-clause ConnectionRefusedError
    handle()

try:
    decode()
except ValueError:
    handle()
except UnicodeDecodeError:  # ruleid: unreachable-except-clause UnicodeDecodeError
    handle()

# A parenthesised type before `as` is still the type, on either side.
try:
    work()
except Exception:
    handle()
except (ValueError) as ex:  # ruleid: unreachable-except-clause ValueError
    handle(ex)

try:
    work()
except (Exception) as ex:
    handle(ex)
except ValueError:  # ruleid: unreachable-except-clause ValueError
    handle()

# Two members of one tuple, both shadowed: each is its own finding.
try:
    work()
except LookupError:
    handle()
except (KeyError, IndexError):  # ruleid: unreachable-except-clause KeyError IndexError
    handle()

try:
    load()
except ImportError:
    handle()
except ModuleNotFoundError:  # ruleid: unreachable-except-clause ModuleNotFoundError
    handle()

try:
    work()
except NameError:
    handle()
except UnboundLocalError:  # ruleid: unreachable-except-clause UnboundLocalError
    handle()

try:
    work()
except RuntimeError:
    handle()
except (RecursionError, NotImplementedError):  # ruleid: unreachable-except-clause RecursionError NotImplementedError
    handle()

try:
    compile_it()
except SyntaxError:
    handle()
except (IndentationError, TabError):  # ruleid: unreachable-except-clause IndentationError TabError
    handle()

# FP: should NOT match -- subclass first, then superclass (the correct order)
try:
    lookup()
except KeyError:  # ok: unreachable-except-clause
    handle()
except LookupError:  # ok: unreachable-except-clause
    handle()

try:
    open_it()
except FileNotFoundError:  # ok: unreachable-except-clause
    handle()
except OSError:  # ok: unreachable-except-clause
    handle()

# FP: should NOT match -- unrelated builtin types
try:
    work()
except ValueError:  # ok: unreachable-except-clause
    handle()
except KeyError:  # ok: unreachable-except-clause
    handle()

# FP: should NOT match -- user-defined names are not resolved
try:
    work()
except MyBaseError:  # ok: unreachable-except-clause
    handle()
except MySubError:  # ok: unreachable-except-clause
    handle()

try:
    work()
except errors.LookupError:  # ok: unreachable-except-clause
    handle()
except KeyError:  # ok: unreachable-except-clause
    handle()

# FP: should NOT match -- the superclass is in a different try statement
try:
    work()
except Exception:  # ok: unreachable-except-clause
    try:
        inner()
    except ValueError:  # ok: unreachable-except-clause
        handle()

# FP: should NOT match -- a later superclass does not shadow an earlier subclass
try:
    work()
except ValueError:  # ok: unreachable-except-clause
    handle()
except Exception:  # ok: unreachable-except-clause
    handle()

# FP: should NOT match -- an inner try nested in a later outer clause is its
# own try statement; the outer LookupError does not shadow the inner KeyError
try:
    work()
except LookupError:  # ok: unreachable-except-clause
    handle()
except ValueError:  # ok: unreachable-except-clause
    try:
        inner()
    except KeyError:  # ok: unreachable-except-clause
        handle()

# FP: should NOT match -- a dotted subclass name is not resolved
try:
    work()
except LookupError:  # ok: unreachable-except-clause
    handle()
except mylib.KeyError:  # ok: unreachable-except-clause
    handle()
