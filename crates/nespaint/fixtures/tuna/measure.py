"""Measure Tuna.png. Every number in README.md and tests/tuna.rs comes from here.

    python3 measure.py Tuna.png      # numpy and Pillow; nothing else

Part one fits the corners and reads edges, fills and strokes. Part two fits the
shadows as a blurred box (alpha = peak * erfc) and bounds the small elements.
"""
import sys, math
from PIL import Image
import numpy as np

im = np.asarray(Image.open(sys.argv[1]).convert('RGBA')).astype(float)
A = im[..., 3]
L = im[..., :3].mean(axis=2)

def edge_profile_alpha(x0, y0, ys, xr):
    """For rows y in ys, sub-pixel x where alpha crosses 128 scanning right from xr[0]."""
    out = []
    for y in ys:
        row = A[y, xr[0]:xr[1]]
        idx = np.argmax(row >= 128)
        if row[idx] < 128: out.append(None); continue
        i = idx
        a0, a1 = (row[i-1] if i > 0 else 0), row[i]
        frac = (128 - a0) / (a1 - a0) if a1 != a0 else 0
        out.append(xr[0] + i - 1 + frac + 0.5)
    return out

def fit_corner(pts, left, top, name):
    # pts: (y, x) of the boundary, pixel-centre coords. Fit superellipse
    # |dx/r|^n + |dy/r|^n = 1 about centre (left+r, top+r).
    best = None
    for r in np.arange(4, 140, 0.5):
        for n in np.arange(2.0, 6.01, 0.1):
            err = 0; k = 0
            for (y, x) in pts:
                if x is None: continue
                v = (top + r) - y
                if v < 0 or v > r: continue
                u = (1 - (v / r) ** n) ** (1 / n) * r
                xm = left + r - u
                err += (xm - x) ** 2; k += 1
            if k < 4: continue
            e = math.sqrt(err / k)
            if best is None or e < best[0]: best = (e, r, n)
    # also best pure circle
    circ = None
    for r in np.arange(4, 140, 0.5):
        err = 0; k = 0
        for (y, x) in pts:
            if x is None: continue
            v = (top + r) - y
            if v < 0 or v > r: continue
            xm = left + r - math.sqrt(r*r - v*v)
            err += (xm - x) ** 2; k += 1
        if k < 4: continue
        e = math.sqrt(err / k)
        if circ is None or e < circ[0]: circ = (e, r)
    print(f"{name}: superellipse r={best[1]}px n={best[2]:.1f} rms={best[0]:.2f}px | circle r={circ[1]}px rms={circ[0]:.2f}px")

# --- outer panels, alpha edge ---
ys = range(127, 260)
fit_corner(list(zip(ys, edge_profile_alpha(0, 0, ys, (100, 400)))), 127.0, 127.0, "top panel TL")
ys = range(624, 720)
fit_corner(list(zip(ys, edge_profile_alpha(0, 0, ys, (360, 700)))), 381.0, 624.0, "results TL")

# --- tiles: edge by luminance crossing the stroke peak ---
def edge_lum(ys, xr, thresh):
    out = []
    for y in ys:
        row = L[y, xr[0]:xr[1]]
        idx = np.argmax(row >= thresh)
        out.append(xr[0] + idx + 0.5 if row[idx] >= thresh else None)
    return out
ys = range(159, 300)
fit_corner(list(zip(ys, edge_lum(ys, (150, 400), 60))), 159.0, 159.0, "tile1 TL (stroke)")
ys = range(159, 300)
fit_corner(list(zip(ys, [None if v is None else v for v in edge_lum(ys, (1015, 1200), 90)])), 1022.0, 159.0, "tile3 ring TL")

# --- fills ---
def col(x, y0, y1, step):
    return [(y, tuple(int(v) for v in im[y, x])) for y in range(y0, y1, step)]
print("tile1 fill down x=180:", col(180, 165, 560, 30))
print("tile2 fill down x=620:", col(620, 165, 560, 30))
print("panel fill between tiles x=575:", col(575, 135, 590, 40))
print("results fill down x=420:", col(420, 700, 1520, 60))
print("results fill across y=1000:", [(x, tuple(int(v) for v in im[1000, x])) for x in range(390, 1200, 80)])
print("results header y=660:", [(x, tuple(int(v) for v in im[660, x])) for x in range(390, 1200, 100)])
print("header divider x=500 y 688..697:", col(500, 686, 698, 1))

# --- shadow: alpha below and beside panels ---
print("shadow below top panel x=790:", [(y, int(A[y, 790])) for y in range(590, 624)])
print("shadow above top panel x=790:", [(y, int(A[y, 790])) for y in range(60, 130, 4)])
print("shadow left top panel y=360:", [(x, int(A[360, x])) for x in range(40, 130, 4)])
print("shadow below results x=790:", [(y, int(A[y, 790])) for y in range(1520, 1652, 6)])
print("shadow left results y=1000:", [(x, int(A[1000, x])) for x in range(250, 384, 6)])
print("shadow right results y=1000:", [(x, int(A[1000, x])) for x in range(1200, 1330, 6)])
print("shadow rgb below results:", [tuple(int(v) for v in im[y, 790]) for y in range(1525, 1600, 15)])

# --- strokes across edges ---
print("top panel left edge y=360:", [(x, tuple(int(v) for v in im[360, x])) for x in range(124, 134)])
print("top panel top edge x=790:", [(y, tuple(int(v) for v in im[y, 790])) for y in range(124, 134)])
print("top panel bottom edge x=790:", [(y, tuple(int(v) for v in im[y, 790])) for y in range(586, 596)])
print("tile1 left edge y=360:", [(x, tuple(int(v) for v in im[360, x])) for x in range(156, 166)])
print("tile1 top edge x=360:", [(y, tuple(int(v) for v in im[y, 360])) for y in range(156, 166)])
print("tile1 bottom edge x=360:", [(y, tuple(int(v) for v in im[y, 360])) for y in range(554, 564)])
print("tile3 ring y=360:", [(x, tuple(int(v) for v in im[360, x])) for x in range(1018, 1030)])
print("results left edge y=1000:", [(x, tuple(int(v) for v in im[1000, x])) for x in range(378, 388)])
print("results top edge x=790:", [(y, tuple(int(v) for v in im[y, 790])) for y in range(620, 630)])

# --- part two ---
import sys
import numpy as np, math
from PIL import Image
from math import erf, sqrt
im=np.asarray(Image.open(sys.argv[1]).convert('RGBA')).astype(float); A=im[...,3]; L=im[...,:3].mean(2)
def erfc(x):
    z=np.abs(x); t=1/(1+0.3275911*z)
    y=t*(0.254829592+t*(-0.284496736+t*(1.421413741+t*(-1.453152027+t*1.061405429))))*np.exp(-z*z)
    return np.where(x>=0,y,2-y)
def fit(samples,name):
    d=np.array([x for x,_ in samples],float); v=np.array([y for _,y in samples],float)
    a=np.arange(10,160,2.0)[:,None,None,None]; s=np.arange(4,60,1.0)[None,:,None,None]; o=np.arange(-40,40,2.0)[None,None,:,None]
    m=a*0.5*erfc((d[None,None,None,:]+o)/(s*sqrt(2)))
    E=((m-v)**2).sum(-1); i=np.unravel_index(E.argmin(),E.shape)
    e,a,s,o=E[i],a.ravel()[i[0]],s.ravel()[i[1]],o.ravel()[i[2]]; print(f"{name}: peak_alpha={a:.0f} sigma={s}px offset={-o}px (outward) rms={sqrt(e/len(samples)):.2f}")
# distances outward from the panel edge
fit([(127-x,A[360,x]) for x in range(20,126)],"top panel, left side")
fit([(127-y,A[y,790]) for y in range(10,126)],"top panel, top side")
fit([(x-1456,A[360,x]) for x in range(1458,1584)],"top panel, right side")
fit([(381-x,A[1000,x]) for x in range(200,380)],"results, left")
fit([(x-1202,A[1000,x]) for x in range(1204,1400)],"results, right")
fit([(y-1523,A[y,790]) for y in range(1525,1652)],"results, bottom")
# element bboxes by thresholding
def bbox(x0,y0,x1,y1,cond):
    sub=cond[y0:y1,x0:x1]; ys,xs=np.nonzero(sub)
    return (x0+xs.min(),y0+ys.min(),x0+xs.max()+1,y0+ys.max()+1) if len(xs) else None
white=(L>200)&(A>200)
print("thumbnail", bbox(240,220,480,440,white))
print("caption1 'Amazon BR'", bbox(200,440,520,500,white))
print("caption2 'Run with Input...'", bbox(620,440,960,500,white))
print("play triangle", bbox(740,280,840,380,(L>200)))
circ=(L>80)&(L<120)
print("play circle", bbox(700,240,880,420,(L>85)))
print("header '0 results'", bbox(395,640,520,680,white))
print("placeholder 'Type text ...'", bbox(720,1040,960,1110,(L>60)&(L<120)))
print("placeholder icon 'A|'", bbox(650,1040,720,1110,(L>60)))
print("caret", bbox(1050,180,1100,280,(im[...,0]>90)&(im[...,2]>90)&(im[...,1]<90)))
print("keycap pill tile2", bbox(890,495,985,550,(L>40)&(L<75)))
print("header pill", bbox(1040,630,1190,690,(L>40)&(L<75)))
print("trophy/sort glyphs", bbox(1060,640,1120,680,(L>150)))
print("^O glyphs", bbox(1120,640,1175,680,(L>70)))
# colours
for n,(x,y) in {"play circle fill":(740,330),"triangle":(795,330),"thumb":(440,410),"caption":(300,463),"pill fill tile2":(930,510),"pill edge":(903,523),"header pill fill":(1100,650),"placeholder text":(760,1078),"caret":(1071,230),"tile3 inside":(1200,400)}.items():
    print(n,(x,y),tuple(int(v) for v in im[y,x]))
# thumbnail corner
print("thumb top-left row 234:",[(x,int(L[234,x])) for x in range(262,274)])
print("thumb col 264:",[(y,int(L[y,264])) for y in range(232,244)])
