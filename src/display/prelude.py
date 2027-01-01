import json

_display = {}


def _clean(**fields):
    return {name: value for name, value in fields.items() if value is not None}


def rows(*items):
    return {"rows": list(items)}


def columns(*items):
    return {"columns": list(items)}


def fixed(size, show):
    return {"fixed": {"size": size, "show": show}}


def choice(show, min_width=None, min_height=None, min_height_per_host=None):
    return _clean(show=show, min_width=min_width, min_height=min_height,
                  min_height_per_host=min_height_per_host)


def fit(*choices):
    return {"fit": [item if "show" in item else {"show": item} for item in choices]}


def each_host(height, show):
    return {"each_host": {"height": height, "show": show}}


def host(name, show):
    return {"host": {"name": name, "show": show}}


def when(has, show):
    return {"when": {"has": has, "show": show}}


def box(title, show, color=None):
    return {"box": _clean(title=title, show=show, color=color)}


def text(value):
    return {"text": value}


def graph(data, max=None):
    return {"graph": _clean(data=data, max=max)}


def mirror(up, down, max=None):
    return {"mirror": _clean(up=up, down=down, max=max)}


def meter(label, data, max=None):
    return {"meter": _clean(label=label, data=data, max=max)}


def cores():
    return {"cores": {}}


def processes():
    return {"processes": {}}


def portrait():
    return {"portrait": {}}


def dashboard(title, *items):
    _display.update(format="gila-display/1", title=title,
                    show=items[0] if len(items) == 1 else rows(*items))


