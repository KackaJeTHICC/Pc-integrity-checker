# Draws the icon: a chip with a check mark. Run it here with Pillow installed.
from PIL import Image, ImageDraw
S=1024
def draw(size):
    im=Image.new("RGBA",(S,S),(0,0,0,0)); d=ImageDraw.Draw(im)
    small=size<=24
    blue=(47,111,191,255); white=(255,255,255,255); dark=(104,146,204,255)
    m=150 if not small else 90
    # legs
    n=3 if small else 4; w=74 if not small else 96
    for k in range(n):
        c=m+ (S-2*m)*(k+1)/(n+1)
        for box in [(c-w/2,20,c+w/2,S-20),(20,c-w/2,S-20,c+w/2)]:
            d.rounded_rectangle(box,radius=w/2.6,fill=dark)
    d.rounded_rectangle((m,m,S-m,S-m),radius=130,fill=blue)
    t=118 if not small else 165
    p=[(330,530),(462,662),(706,392)]
    d.line(p,fill=white,width=t,joint="curve")
    for x,y in p: d.ellipse((x-t/2,y-t/2,x+t/2,y+t/2),fill=white)
    return im.resize((size,size),Image.LANCZOS)
sizes=[16,20,24,32,40,48,64,128,256]
ims=[draw(s) for s in sizes]
ims[-1].save("icon.ico",sizes=[(s,s) for s in sizes],append_images=ims[:-1])
open("icon-64.rgba","wb").write(ims[-1].resize((64,64),Image.LANCZOS).tobytes())
