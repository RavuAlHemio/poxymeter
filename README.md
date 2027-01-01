# Poxymeter

An attempt to obtain readings from a newer CMS50 pulse oximeter (CMS50F and probably later models) without using the SpO2 Assistant application.

## Recordings

The oximeter can record without a computer. Connect it afterwards to fetch the recordings:

```
poxymeter list-files
poxymeter read-file 1 > recording.csv
```

There is one line per second. A value of 255 means that there was no valid reading. Reading a recording does not delete it from the oximeter.

## Acknowledgements

* Tomasz Moń, author of [USBPcap](https://desowin.org/usbpcap/), the USB capture tool for Windows
