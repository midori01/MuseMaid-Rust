"""Paste avatars into a template image; the job is JSON in argv[1]."""
import json
import sys

from PIL import Image

job = json.loads(sys.argv[1])


def paste(base, template, avatar, position, swap):
    mask = Image.open(f"{job['dir']}/mask{template}.png").convert("RGBA")
    if mask.width < avatar.width and mask.height < avatar.height:
        scale = mask.height / avatar.height
        avatar = avatar.resize((int(avatar.width * scale), int(avatar.height * scale)), Image.LANCZOS)
    cut = Image.new("RGBA", mask.size)
    cut.paste(avatar.crop((0, 0, *mask.size)), mask=mask)
    if not swap:
        base.paste(cut, tuple(position), cut)
        return base
    # The avatar shows through the holes of the template.
    behind = Image.new("RGBA", base.size)
    behind.paste(cut, tuple(position), cut)
    behind.paste(base, (0, 0), base)
    return behind


def fit(image):
    """Stickers have a longer side of 512 pixels."""
    longer = max(image.size)
    if longer == 512:
        return image
    return image.resize(tuple(int(side * 512 / longer) for side in image.size), Image.LANCZOS)


image = Image.open(f"{job['dir']}/eat{job['layers'][0]['template']}.png").convert("RGBA")
for layer in job["layers"]:
    avatar = Image.open(layer["avatar"]).convert("RGB")
    if layer["rotate"]:
        avatar = avatar.rotate(180)
    image = paste(image, layer["template"], avatar, layer["position"], layer["swap"])
fit(image).save(job["out"])
